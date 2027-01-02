"""Small source-text guard for the product layer guides; semantic review is still required."""

import re
import subprocess
import sys
import tomllib
from pathlib import Path

from production_loc import api_javascript_files

ATTR = re.compile(r"#\s*!?\s*\[([^\]]*)\]", re.DOTALL)
TEST_ATTR = re.compile(r"^(?:\w+\s*::\s*)*(?:test|bench)\b")
TEST_CFG = re.compile(r'\btest\b|"[^"\n]*(?:test|bench|mock|fixture|fault)[^"\n]*"')
CFG_MACRO = re.compile(r"\bcfg\s*!\s*\(([^;]*)\)", re.DOTALL)
IMPL = re.compile(
    r"\b(?:struct|enum|trait|impl|union|static|const|let|if|else|match|loop|while|for)\b|\bmacro_rules\s*!"
)
DOC_CODE = re.compile(r"^\s*(?:///|//!)\s*```", re.MULTILINE)
# The test-only cargo features product source may name (worker-fault from
# layerfs-project#177/#179 E/#828; daemon-fault and store-fault from #214;
# trial-fault from #433). No
# shipped build turns any of them on: `fault_feature_violations` refuses a
# default, or a feature or dependency that turns one on, except the declared
# forward edge from an upper owning crate to its lower owning crate.
FAULT_FEATURES = {
    "worker-fault": {
        "files": {
            "layerfs-api": ("src/worker/",),
            "layerfs-store": ("src/admin/host_worker/",),
        },
        "forwards": {
            "layerfs-api": ("layerfs-store/worker-fault",),
        },
    },
    "daemon-fault": {
        "files": {
            "layerfs-daemon": (
                "src/workspace/mod.rs",
                "src/workspace/fault.rs",
                "src/workspace/route/",
                "src/workspace/fuse/",
                "src/workspace/nfs/",
                "src/workspace/teardown/",
            ),
            "layerfs-store-service": ("src/workspace/owner/reclaim/",),
        },
        "forwards": {
            "layerfs-daemon": ("layerfs-store-service/daemon-fault",),
        },
    },
    "trial-fault": {
        "files": {
            "layerfs-storage": ("src/handle.rs", "src/save/prepare/trials.rs"),
        },
        "forwards": {},
    },
    "store-fault": {
        "files": {
            "layerfs-persistence": (
                "src/backend/mod.rs",
                "src/backend/fault.rs",
                "src/backend/sqlite/upgrade/",
                "src/backend/sqlite/session/",
                "src/backend/postgresql/upgrade/",
                "src/internals.rs",
            ),
            "layerfs-store": (
                "src/admin/mod.rs",
                "src/admin/fault.rs",
                "src/admin/stage.rs",
                "src/admin/maintenance/upgrade.rs",
                "src/admin/open/close.rs",
                "src/backup/jobs/",
                "src/data/project/export/destination.rs",
            ),
            # The stage stop tests (stopfix E1) build the `layerfs` command
            # with the Store's stage boundaries; `signals.rs` alone names it,
            # for the command's own point after its answer (stopfix v1).
            "layerfs-cli": ("src/signals.rs",),
        },
        "forwards": {
            "layerfs-store": ("layerfs-persistence/store-fault",),
            "layerfs-cli": ("layerfs-store/store-fault",),
        },
    },
}
FAULT_FEATURE_CFGS = {name: re.compile(rf'feature\s*=\s*"{re.escape(name)}"') for name in FAULT_FEATURES}
UNSAFE = re.compile(r"\bunsafe\b")
# Names the owner removed for good (2026-12-02): the Commit producer-count
# variable selected nothing (one producer holds by construction) and must not
# reappear in source, tests, tools or current docs. Spelled in parts so this
# file does not name it. Frozen history keeps what it recorded.
RETIRED_NAMES = ("LAYERFS_CONSTRUCTION" + "_WORKERS",)
RETIRED_NAME = "retired name: removed by the owner (2026-12-02); it must not reappear"
FROZEN_HISTORY = ("docs/release-notes/", "docs/releases/", "docs/research/")
# No AI tool or bot is credited on a commit (owner, 2026-12-06): GitHub's
# contributors graph counts commit authors and `Co-authored-by:` lines. Match
# the tools' addresses and handles, not given names a person may have.
AI_IDENTITY = re.compile(
    r"@anthropic\.com|@openai\.com|@cursor\.com|cursoragent|devin-ai|\[bot\]|\bcodex\b|chatgpt|\bcopilot\b|gemini",
    re.IGNORECASE,
)
CO_AUTHOR = re.compile(r"^\s*co-authored-by:(.*)$", re.IGNORECASE)
AI_CO_AUTHOR = "AI co-author: commits credit no AI tool or bot (owner, 2026-12-06)"
AI_AUTHOR = "AI author: a commit's author is a person (owner, 2026-12-06)"

# Crates whose `unsafe` surface is bounded. layerfs-storage keeps one audited
# FFI module (encoding/codec.rs); Persistence has the owner-authorized macOS
# seal file-control module; layerfs-os reads macOS process facts through
# proc_pidinfo in process/darwin.rs (moved with LocalProcess from the Sandbox
# backend, layerfs-project#112, so the home and the drivers share it),
# marks a spawned child's descriptors close-on-exec in process/inherit.rs
# (#833 review) and sets the CLI's handler for a signal taken after its
# wait failed in process/exit_on.rs (layerfs-project#373 review 7) and gives
# freed heap memory back with glibc's malloc_trim in process/trim.rs
# (layerfs-project#352, owner approved 2026-12-14), and limits the heap of the
# `layerfs` command with its mallopt (layerfs-project#544, owner approved
# 2027-01-01); the Sandbox installs the namespaces command filter (two prctl
# calls, D-8, after emptying the command's signal mask) and forks the helper and
# its command into their cgroups (one clone3, #113) in
# backend/namespaces/seccomp.rs.
# Their siblings stay unsafe-free. The comment in a lint name (`unsafe_code`) is not
# the bare word, so attr lines never trip the scan once comments are stripped.
UNSAFE_AUDITED_MODULE = {
    "layerfs-storage": ("src/encoding/codec.rs",),
    "layerfs-persistence": ("src/backend/sqlite/lifecycle/file_control.rs",),
    "layerfs-os": (
        "src/process/darwin.rs",
        "src/process/inherit.rs",
        "src/process/exit_on.rs",
        "src/process/trim.rs",
    ),
    "layerfs-sandbox": ("src/backend/namespaces/seccomp.rs",),
}
UNSAFE_FREE_CRATES = (
    "layerfs-content",
    "layerfs-telemetry",
    "layerfs-project",
    "layerfs-overlay",
    "layerfs-vfs",
    "layerfs-store-service",
    "layerfs-protocol",
    "layerfs-fuse",
    "layerfs-nfs",
    "layerfs-daemon",
    "layerfs-api",
    "layerfs-cli",
    "layerfs-home",
    "layerfs-machine",
    "layerfs-store",
    "layerfs-workspace",
    "layerfs-inspect",
)
UNSAFE_ROOT_ATTR = {
    "layerfs-storage": "#![deny(unsafe_code)]",
    "layerfs-content": "#![forbid(unsafe_code)]",
    "layerfs-telemetry": "#![forbid(unsafe_code)]",
    "layerfs-persistence": "#![deny(unsafe_code)]",
    "layerfs-project": "#![forbid(unsafe_code)]",
    "layerfs-overlay": "#![forbid(unsafe_code)]",
    "layerfs-vfs": "#![forbid(unsafe_code)]",
    "layerfs-store-service": "#![forbid(unsafe_code)]",
    "layerfs-protocol": "#![forbid(unsafe_code)]",
    "layerfs-os": "#![deny(unsafe_code)]",
    "layerfs-fuse": "#![forbid(unsafe_code)]",
    "layerfs-nfs": "#![forbid(unsafe_code)]",
    "layerfs-daemon": "#![forbid(unsafe_code)]",
    "layerfs-api": "#![forbid(unsafe_code)]",
    "layerfs-cli": "#![forbid(unsafe_code)]",
    "layerfs-home": "#![forbid(unsafe_code)]",
    "layerfs-machine": "#![forbid(unsafe_code)]",
    "layerfs-store": "#![forbid(unsafe_code)]",
    "layerfs-sandbox": "#![deny(unsafe_code)]",
    "layerfs-workspace": "#![forbid(unsafe_code)]",
    "layerfs-inspect": "#![forbid(unsafe_code)]",
}

# First-party production edges; third-party approvals and the locked graph are
# checked separately. The combined SQLite adapter is the active provider.
ALLOWED_DEPENDENCIES = {
    "layerfs-node": {"layerfs-api", "layerfs-protocol"},
    "layerfs-telemetry": set(),
    "layerfs-content": {"layerfs-telemetry"},
    "layerfs-storage": {"layerfs-content", "layerfs-telemetry"},
    "layerfs-history": {"layerfs-content"},
    "layerfs-persistence": {
        "layerfs-storage",
        "layerfs-history",
        "layerfs-content",
        "layerfs-telemetry",
        # a GC intent owner's boot and process, as its writer recorded them
        "layerfs-os",
    },
    "layerfs-project": {
        "layerfs-content",
        "layerfs-storage",
        "layerfs-history",
        "layerfs-telemetry",
        "layerfs-persistence",
        "layerfs-protocol",
        "layerfs-os",
    },
    "layerfs-overlay": set(),
    # Workspace filesystem semantics with the route-neutral kernel ports FUSE
    # and NFS serve over (#828: was layerfs-workspace and layerfs-mount-ports).
    "layerfs-vfs": {"layerfs-content", "layerfs-overlay", "layerfs-telemetry"},
    "layerfs-fuse": {"layerfs-content", "layerfs-overlay", "layerfs-vfs"},
    # The NFS export reuses the kernel ports and operations; never fuse or daemon.
    "layerfs-nfs": {"layerfs-content", "layerfs-overlay", "layerfs-vfs"},
    # The Store engine (#352 F-020): the SDK's Store calls in-process and the
    # Store/overlay ports daemon Workspace Commits use; it opens the Store.
    "layerfs-store-service": {
        "layerfs-overlay",
        "layerfs-vfs",
        "layerfs-protocol",
        "layerfs-os",
        "layerfs-content",
        "layerfs-storage",
        "layerfs-history",
        "layerfs-persistence",
        "layerfs-telemetry",
    },
    # Concrete Store open/install belongs to application composition. The
    # provider-independent daemon store/ subtree has a narrower source boundary.
    "layerfs-daemon": {
        "layerfs-overlay",
        "layerfs-vfs",
        "layerfs-store-service",
        "layerfs-fuse",
        "layerfs-nfs",
        "layerfs-protocol",
        "layerfs-os",
        "layerfs-content",
        "layerfs-storage",
        "layerfs-history",
        "layerfs-persistence",
        "layerfs-telemetry",
    },
    # How LayerFS processes talk (#828: the wire half of layerfs-bridge).
    "layerfs-protocol": {"layerfs-content", "layerfs-history"},
    # What this kernel reports (#828: the process half of layerfs-bridge).
    "layerfs-os": set(),
    # The SDK call surface (#536): the call table and its call machinery
    # over the control crates (#101), and the guest worker's server, whose
    # Store operations take the caller's place view.
    "layerfs-api": {
        "layerfs-home",
        "layerfs-machine",
        "layerfs-store",
        "layerfs-sandbox",
        "layerfs-workspace",
        "layerfs-inspect",
        "layerfs-protocol",
        # the guest worker's server (#828): its Store operations' place view
        "layerfs-store-service",
    },
    # The home and its records (#103): knows no entity and no driver (#112);
    # layerfs-os's process names this process (pid, kernel start time, boot)
    # for an op's owner.
    "layerfs-home": {"layerfs-protocol", "layerfs-os"},
    # Machine records, lifecycle, the worker client and the platform adapters
    # (#104; the adapters only with the `machine` feature). What a machine
    # holds comes from the caller (`MachineUsers`).
    "layerfs-machine": {"layerfs-protocol", "layerfs-os", "layerfs-home"},
    # Store records and calls (#105): its backends, backups and their bucket
    # drivers, projects, placement and leases, and the host worker's Store
    # side. Who uses a Store comes from the caller (`StoreUsers`).
    "layerfs-store": {
        "layerfs-content",
        "layerfs-storage",
        "layerfs-history",
        "layerfs-persistence",
        "layerfs-telemetry",
        "layerfs-protocol",
        "layerfs-os",
        "layerfs-project",
        "layerfs-store-service",
        "layerfs-home",
        "layerfs-machine",
    },
    # Sandboxes and their backends (#106), and what uses a machine or a Store
    # (`users`, implementing the machine and Store crates' users tables).
    "layerfs-sandbox": {
        "layerfs-protocol",
        "layerfs-os",
        "layerfs-history",
        "layerfs-persistence",
        "layerfs-project",
        "layerfs-home",
        "layerfs-machine",
        "layerfs-store",
    },
    # A Sandbox's Workspaces: the workspace calls and their executing side.
    "layerfs-workspace": {
        "layerfs-protocol",
        "layerfs-history",
        "layerfs-home",
        "layerfs-machine",
        "layerfs-store",
        "layerfs-sandbox",
    },
    # The doctors and the reads that span the control entities (#828).
    "layerfs-inspect": {
        "layerfs-protocol",
        "layerfs-os",
        "layerfs-history",
        "layerfs-project",
        "layerfs-store-service",
        "layerfs-home",
        "layerfs-machine",
        "layerfs-store",
        "layerfs-sandbox",
    },
    # The 2.0 front ends (#533): thin layers over the library's call table.
    "layerfs-cli": {
        "layerfs-api",
        "layerfs-protocol",
        "layerfs-os",
        "layerfs-home",
        "layerfs-store",
        "layerfs-sandbox",
    },
}
DOMAIN_CRATES = {"layerfs-content", "layerfs-storage", "layerfs-history"}
LAYER_ORDER = ("core", "engine", "control", "api")
CORE, ENGINE, CONTROL, API = LAYER_ORDER
LAYER = {
    "layerfs-content": CORE,
    "layerfs-history": CORE,
    "layerfs-storage": CORE,
    "layerfs-telemetry": CORE,
    "layerfs-protocol": ENGINE,
    "layerfs-os": ENGINE,
    "layerfs-daemon": ENGINE,
    "layerfs-fuse": ENGINE,
    "layerfs-nfs": ENGINE,
    "layerfs-overlay": ENGINE,
    "layerfs-persistence": ENGINE,
    "layerfs-project": ENGINE,
    "layerfs-store-service": ENGINE,
    "layerfs-vfs": ENGINE,
    # The control layer (#535 connect, renamed control by #101 D-6), one
    # crate per entity (#828): home < machine < store < sandbox < workspace
    # < inspect.
    "layerfs-home": CONTROL,
    "layerfs-machine": CONTROL,
    "layerfs-store": CONTROL,
    "layerfs-sandbox": CONTROL,
    "layerfs-workspace": CONTROL,
    "layerfs-inspect": CONTROL,
    # The public surface under api/crates: the call surface and the 2.0 front
    # ends (#533), the `layerfs` binary and the Node binding.
    "layerfs-api": API,
    "layerfs-cli": API,
    "layerfs-node": API,
}


def layer_violations(name, dependency, kind):
    if dependency.startswith("layerfs-") and dependency not in LAYER:
        return [(1, f"crate missing from layer map: {dependency}")]
    if dependency in LAYER and LAYER_ORDER.index(LAYER[dependency]) > LAYER_ORDER.index(LAYER[name]):
        return [(1, f"upward {kind} edge {name} ({LAYER[name]}) -> {dependency} ({LAYER[dependency]})")]
    return []


CRATE_ROOTS = ("core/crates", "engine/crates", "control/crates", "api/crates", "api")


def crate_directories(root):
    """Every crate root, including unknown crates so the layer map fails closed."""
    return sorted(
        path
        for relative in CRATE_ROOTS
        for path in (root / relative).glob("*")
        if path.is_dir() and (relative != "api" or (path / "Cargo.toml").is_file())
    )


def test_path_violations(path, source, packages):
    """Resolve test includes before checking their owning crate's layer."""
    packages = {root.resolve(): name for root, name in packages.items()}
    path = path.resolve()
    owner = next((root for root in packages if path.is_relative_to(root)), None)
    if owner is None or packages[owner] not in LAYER:
        return []
    found = []
    for match in re.finditer(r'#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]', source):
        target = (path.parent / match[1]).resolve()
        destination = next((root for root in packages if target.is_relative_to(root)), None)
        if destination is None:
            continue
        name, dependency = packages[owner], packages[destination]
        for _, reason in layer_violations(name, dependency, "test #[path]"):
            found.append((source.count("\n", 0, match.start()) + 1, reason))
    return found


ENGINES_AND_CLUSTER2 = {
    "layerfs-s3",
    "layerfs-metadata",
    "layerfs-persistence",
    "layerfs-overlay",
    "layerfs-vfs",
    "layerfs-store-service",
    "layerfs-fuse",
    "layerfs-nfs",
    "layerfs-daemon",
    "layerfs-protocol",
    "layerfs-os",
    "layerfs-home",
    "layerfs-machine",
    "layerfs-store",
    "layerfs-sandbox",
    "layerfs-workspace",
    "layerfs-inspect",
    "layerfs-server",
    "layerfs-sdk",
    "layerfs-api",
    "layerfs-api-core",
}


# Package directories under core/crates that R7-retire removed. Their source
# stays in Git history; a directory or manifest that returns fails the scan.
RETIRED_PACKAGES = (
    "layerfs-server",
    "layerfs-fuse-legacy",
    "layerfs-sandbox-legacy",
    "layerfs-sdk-legacy",
    "layerfs-daemon-legacy",
    "layerfs-bridge-legacy",
    "layerfs-workspace-legacy",
)
RETIRED_PACKAGE = "retired package; its directory was removed and is not restored"


def dependency_violations(source):
    """Check production/build and test edges, including target tables and aliases."""
    manifest = tomllib.loads(source)
    name = manifest.get("package", {}).get("name")
    if name in RETIRED_PACKAGES:
        return [(1, f"{RETIRED_PACKAGE}: {name}")]
    if name not in LAYER:
        return [(1, f"crate missing from layer map: {name}")]
    kinds = ("dependencies", "build-dependencies", "dev-dependencies")
    sections = [(key, manifest.get(key, {})) for key in kinds]
    for target in manifest.get("target", {}).values():
        sections.extend((key, target.get(key, {})) for key in kinds)
    found = []
    for kind, section in sections:
        for alias, specification in section.items():
            dependency = specification.get("package", alias) if isinstance(specification, dict) else alias
            found.extend(layer_violations(name, dependency, kind))
            if LAYER[name] == CORE and dependency == "rusqlite":
                found.append((1, f"rusqlite dependency in core crate {name}"))
            if kind == "dev-dependencies":
                continue
            # Project composes Store setup through Persistence, never a database driver.
            if name in DOMAIN_CRATES | {"layerfs-project"} and dependency in {
                "rusqlite",
                "postgres",
                "tokio-postgres",
                "native-tls",
                "reqwest",
            }:
                guidance = ""
                if name == "layerfs-project" and dependency == "rusqlite":
                    guidance = (
                        "; keep concrete SQLite in layerfs-persistence and expose "
                        "an owning backend-neutral port"
                    )
                found.append((1, f"engine dependency in domain {name} -> {dependency}{guidance}"))
            if dependency.startswith("layerfs-") and dependency not in ALLOWED_DEPENDENCIES[name]:
                found.append((1, f"forbidden production dependency {name} -> {dependency}"))
    return found


# fuser comes from the owner-selected fork at one full revision (#686). Changing
# that revision needs owner approval (docs/policy/code-review.md); this check
# only refuses the ways a build could silently take other fuser source.
FUSER_GIT = "https://github.com/Ephemeral-AI-Lab/fuser.git"
FUSER_SOURCE = f"fuser must come from {FUSER_GIT} at a full 40-hex `rev`"


def is_fuser(alias, specification):
    """By dependency alias, `package` rename, or a `[replace]` key `fuser:<version>`."""
    name = specification.get("package", alias) if isinstance(specification, dict) else alias
    return name.split(":", 1)[0] == "fuser"


def fuser_specifications(manifest):
    kinds = ("dependencies", "build-dependencies", "dev-dependencies")
    tables = [manifest, *manifest.get("target", {}).values()]
    return [
        spec
        for table in tables
        for kind in kinds
        for alias, spec in table.get(kind, {}).items()
        if is_fuser(alias, spec)
    ]


def fuser_source_violations(manifests, lock, config):
    """`manifests` maps a relative path to its parsed Cargo.toml; `config` is the parsed .cargo/config.toml or {}."""
    found, revisions = [], set()
    for name, document in sorted({**manifests, ".cargo/config.toml": config}.items()):
        overrides = [document.get("replace", {}), *document.get("patch", {}).values()]
        if any(is_fuser(alias, spec) for table in overrides for alias, spec in table.items()):
            found.append((name, "fuser [patch]/[replace] override"))
        for spec in fuser_specifications(document):
            pinned = (
                isinstance(spec, dict) and spec.get("git") == FUSER_GIT and not {"branch", "tag", "path"} & set(spec)
            )
            if not pinned or not re.fullmatch(r"[0-9a-f]{40}", spec.get("rev", "")):
                found.append((name, FUSER_SOURCE))
            else:
                revisions.add(spec["rev"])
    sources = config.get("source", {}).items()
    if config.get("paths") or any(FUSER_GIT.removesuffix(".git") in f"{key} {value}" for key, value in sources):
        found.append((".cargo/config.toml", "Cargo path or source override can replace fuser"))
    if len(revisions) > 1:
        found.append(("Cargo.toml", f"fuser manifests disagree on `rev`: {sorted(revisions)}"))
    allowed = {f"git+{FUSER_GIT}?rev={rev}#{rev}" for rev in revisions}
    for package in lock.get("package", []):
        if package.get("name") == "fuser" and package.get("source") not in allowed:
            found.append(("Cargo.lock", f"locked fuser source {package.get('source')!r} is not the manifest's pin"))
    return found


# #535 D11 (owner, 2026-11-03): machine lifecycle is manual. No worker or VM
# idle stop, Sandbox daemon idle close or on-demand machine start returns;
# `machine.start` and `machine.stop` are the only lifecycle entry points.
# The Store connection reaper (store/open.rs) is not lifecycle and stays.
# Amended by the owner on 2026-11-30 (host mode, proposal H-5): a host-mode
# daemon may end itself after an idle grace period. Only its own idle exit
# (the daemon's idle.rs) and the setup file that carries the marker are
# exempt; machines, workers and Sandbox daemons stay manual.
LIFECYCLE = "retired by #535 D11: machine lifecycle is manual (no idle stop, idle close or on-demand start)"
HOST_IDLE_EXIT = (
    "engine/crates/layerfs-daemon/src/application/startup/idle.rs",
    "engine/crates/layerfs-protocol/src/provision/daemon_setup.rs",
)
LIFECYCLE_NAMES = re.compile(
    r"\b(?:serve_until_idle|stop_if_idle|watch_idle|idle_exit_s|IDLE_EXIT_S|guest_stop|"
    r"power_off|start_after|OnDemand)\b|LAYERFS_WORKER_POWEROFF|LAYERFS_DAEMON_IDLE_EXIT"
)


def lifecycle_violations(path, source):
    """Refuse an idle.rs or an idle-stop/on-demand-start name in product source,
    except the host-mode daemon's own idle exit (D11 amendment, H-5)."""
    if any(path.as_posix().endswith(allowed) for allowed in HOST_IDLE_EXIT):
        return []
    if path.name == "idle.rs":
        return [(1, LIFECYCLE)]
    return [(source.count("\n", 0, match.start()) + 1, LIFECYCLE) for match in LIFECYCLE_NAMES.finditer(source)]


def component_violations(path, source):
    """Reject forbidden crate references in domain code and first-party imports."""
    name = crate_name(path)
    if name in RETIRED_PACKAGES:
        return [(1, f"{RETIRED_PACKAGE}: {name}")]
    retired = {
        "layerfs-api": ("/src/client/", "/src/runtime/"),
        "layerfs-daemon": ("/src/upstream/",),
        "layerfs-protocol": ("/src/codec/", "/src/contract/", "/src/native/framing.rs"),
        "layerfs-api-core": ("/src/",),
    }
    if any(part in path.as_posix() for part in retired.get(name, ())):
        return [(1, "retired host-mediated transport path; use direct Store or native control")]
    # #536: management moved into layerfs-control by entity, and the 1.1
    # host/operator paths were deleted. Owner D15 (2026-11-04): the call
    # surface is lib.rs plus one folder per call family, one file per call.
    # layerfs-project#107: the call machinery (calls/) moved back from
    # layerfs-control to layerfs-api, which alone speaks the SDK. `home` is a
    # call family again (home.init, home.get), so it is no retired folder,
    # and #828 put the guest worker's server in layerfs-api `worker/`.
    # layerfs-control is layerfs-inspect since #828.
    moved = {
        "layerfs-api": tuple(f"/src/{part}/" for part in ("host", "family", "fs", "base", "operator")),
        "layerfs-inspect": ("/src/host/", "/src/operator/", "/src/calls/"),
        "layerfs-store-service": ("/src/remote/",),
    }
    if any(part in path.as_posix() for part in moved.get(name, ())):
        return [(1, "retired by #536: management lives in the control crates by entity")]
    found = lifecycle_violations(path, source)
    if name not in ALLOWED_DEPENDENCIES:
        return found
    if name == "layerfs-daemon" and "/src/store/" in path.as_posix():
        concrete = r"\b(?:layerfs_persistence|layerfs_api|layerfs_bridge|rusqlite|sqlite)\s*::|\b(?:Path|PathBuf)\b"
        for match in re.finditer(concrete, source):
            found.append(
                (
                    source.count("\n", 0, match.start()) + 1,
                    "concrete provider/transport/path in daemon store/; use opened Storage/History ports",
                )
            )
    if name in DOMAIN_CRATES:
        for dependency in ENGINES_AND_CLUSTER2:
            spelling = dependency.replace("-", "[-_]")
            for match in re.finditer(r"\b" + spelling + r"\b", source):
                found.append(
                    (source.count("\n", 0, match.start()) + 1, f"domain source names forbidden component {dependency}")
                )
    for match in re.finditer(r"\b(layerfs_[a-z0-9_]+)\s*::", source):
        dependency = match[1].replace("_", "-")
        if dependency != name and dependency not in ALLOWED_DEPENDENCIES[name]:
            found.append(
                (
                    source.count("\n", 0, match.start()) + 1,
                    f"forbidden first-party source import {name} -> {dependency}",
                )
            )
    return found


def crate_name(path):
    """The product crate a path belongs to, when it belongs to one."""
    parts = path.parts
    for index, part in enumerate(parts):
        if part == "crates" and index + 1 < len(parts):
            if parts[index + 1] == "layerfs-api" and index + 2 < len(parts) and parts[index + 2] == "core":
                return "layerfs-api-core"
            return parts[index + 1]
    return None


# Existing sites keep their own policy. A new site needs a reason beside its path.
SHARED_PARTS = (
    (
        "flock",
        re.compile(r"\bflock\s*\("),
        "layerfs_home::lock::flock",
        {
            "control/crates/layerfs-home/src/lock/flock.rs",
        },
    ),
    (
        "AuthenticatedObjects",
        re.compile(r"\bimpl\b[^{};]*\bAuthenticatedObjects\s+for\b"),
        "an existing object reader",
        {
            "core/crates/layerfs-content/src/compare/memo.rs",
            "core/crates/layerfs-content/src/compare/named.rs",
            "core/crates/layerfs-content/src/compare/tree.rs",
            "core/crates/layerfs-content/src/filesystem/objects.rs",
            "core/crates/layerfs-content/src/merge/pages.rs",
            "core/crates/layerfs-content/src/verify/window.rs",
            "core/crates/layerfs-storage/src/read/provider.rs",
            "core/crates/layerfs-storage/src/save/provider.rs",
            "engine/crates/layerfs-persistence/src/diagnostic/reader.rs",
            "engine/crates/layerfs-store-service/src/families/file/list.rs",
            "engine/crates/layerfs-store-service/src/filesystem/cache.rs",
            "engine/crates/layerfs-store-service/src/filesystem/versions.rs",
            "engine/crates/layerfs-store-service/src/store/ports.rs",
            "engine/crates/layerfs-store-service/src/workspace/commit/captured.rs",
            "engine/crates/layerfs-store-service/src/workspace/commit/pipeline.rs",
            "engine/crates/layerfs-vfs/src/base/fetch.rs",
        },
    ),
    (
        "sleep",
        re.compile(r"\bthread\s*::\s*sleep\b"),
        "layerfs_os::process::wait for child and process deadlines",
        {
            "api/crates/layerfs-api/src/worker/fault.rs",
            "api/crates/layerfs-api/src/worker/serve.rs",
            "control/crates/layerfs-home/src/lock/entity.rs",
            "control/crates/layerfs-home/src/lock/home.rs",
            "control/crates/layerfs-machine/src/lifecycle/host.rs",
            "control/crates/layerfs-machine/src/route/host/client.rs",
            "control/crates/layerfs-machine/src/setup/tool.rs",
            "control/crates/layerfs-machine/src/setup/worker.rs",
            "control/crates/layerfs-sandbox/src/backend/namespaces/instance/create.rs",
            "control/crates/layerfs-sandbox/src/backend/namespaces/instance/handle.rs",
            "control/crates/layerfs-sandbox/src/backend/namespaces/network/lock.rs",
            "control/crates/layerfs-sandbox/src/backend/process/instance/groups.rs",
            "control/crates/layerfs-sandbox/src/bin/layerfs-sandbox-helper/init.rs",
            "control/crates/layerfs-sandbox/src/image/copy/lock.rs",
            "control/crates/layerfs-sandbox/src/route/daemon/channel/pool.rs",
            "control/crates/layerfs-sandbox/src/runtime/stop.rs",
            "control/crates/layerfs-sandbox/src/spawn/listener.rs",
            "control/crates/layerfs-store/src/admin/host_worker/server.rs",
            "control/crates/layerfs-store/src/admin/maintenance/upgrade.rs",
            "control/crates/layerfs-store/src/admin/open/close.rs",
            "control/crates/layerfs-store/src/admin/stage.rs",
            "control/crates/layerfs-store/src/data/project/record/discovery.rs",
            "engine/crates/layerfs-daemon/src/application/connection/workers.rs",
            "engine/crates/layerfs-daemon/src/application/startup/idle.rs",
            "engine/crates/layerfs-fuse/src/fusermount.rs",
            "engine/crates/layerfs-nfs/src/server.rs",
            "engine/crates/layerfs-os/src/network.rs",
            "engine/crates/layerfs-os/src/process/retained.rs",
            "engine/crates/layerfs-os/src/process/wait.rs",
            "engine/crates/layerfs-persistence/src/backend/fault.rs",
            "engine/crates/layerfs-persistence/src/backend/postgresql/compact/cleanup.rs",
            "engine/crates/layerfs-persistence/src/backend/postgresql/session/publication.rs",
            "engine/crates/layerfs-persistence/src/backend/postgresql/upgrade/run.rs",
            "engine/crates/layerfs-persistence/src/backend/sqlite/compact/build.rs",
            "engine/crates/layerfs-persistence/src/backend/sqlite/upgrade/run.rs",
            # SQLite forgets interrupts between statements. A scoped thread
            # must be joined even after its caller's deadline. Keep sending
            # interrupts until it exits, beyond any process wait deadline.
            "engine/crates/layerfs-persistence/src/diagnostic/pipeline.rs",
            "engine/crates/layerfs-store-service/src/workspace/commit/live.rs",
        },
    ),
    (
        "now_ms",
        re.compile(r"\bfn\s+now_ms\b"),
        "layerfs_os::clock::now_ms",
        {
            "engine/crates/layerfs-os/src/clock.rs",
        },
    ),
    (
        "/proc/self/ns/pid",
        re.compile(r'"/proc/self/ns/pid"'),
        "layerfs_os::process::pid_namespace",
        {
            "engine/crates/layerfs-os/src/process/namespace.rs",
        },
    ),
    (
        "/dev/urandom",
        re.compile(r'"/dev/urandom"'),
        "layerfs_os::random::fill",
        {
            "engine/crates/layerfs-os/src/random.rs",
        },
    ),
    (
        "hex",
        re.compile(r"\bfn\s+hex\s*\(\s*bytes\s*:\s*&\s*\[u8\]"),
        "layerfs_content::object::hex::hex",
        {
            "core/crates/layerfs-content/src/object/hex.rs",
        },
    ),
)


def shared_part_violations(path, source):
    """Reject a listed spelling in a new product file, skipping Rust comments."""
    for word, pattern, alternative, homes in SHARED_PARTS:
        if word not in source or path.as_posix() in homes:
            continue
        match = pattern.search(source)
        if not match:
            continue
        # Only tokenize candidate files. Comments and quoted examples do not count.
        _, offsets = rust_tokens(source, paths=True)
        starts = set(offsets)
        for hit in pattern.finditer(source):
            if hit.start() in starts:
                line = source.count("\n", 0, hit.start()) + 1
                yield line, f"use {alternative} or document why this file needs its own implementation"
                break


def unsafe_violations(path, source):
    """Enforce each crate's documented unsafe boundary."""
    found = []
    crate = crate_name(path)
    if crate is None or crate not in UNSAFE_ROOT_ATTR or path.suffix != ".rs":
        return found
    relative = Path(*path.parts[path.parts.index("src") :])
    code = "\n".join(line.split("//", 1)[0] for line in source.splitlines())
    if UNSAFE.search(code) and (crate in UNSAFE_FREE_CRATES or str(relative) not in UNSAFE_AUDITED_MODULE[crate]):
        found.append((1, "unsafe outside the audited module boundary; see core/AGENTS.md"))
    if relative == Path("src/lib.rs") and UNSAFE_ROOT_ATTR[crate] not in source:
        found.append((1, f"crate root must declare {UNSAFE_ROOT_ATTR[crate]}"))
    return found


def _matches_owned_path(relative, owned):
    return any(relative.startswith(prefix) if prefix.endswith("/") else relative == prefix for prefix in owned)


def fault_feature_cfg(path, body):
    """True for a cfg naming only one declared fault feature in an owning file."""
    parts = path.parts
    if "src" not in parts:
        return False
    crate = crate_name(path)
    relative = "/".join(parts[parts.index("src") :])
    for feature, spec in FAULT_FEATURES.items():
        owned = spec["files"].get(crate)
        if owned is None or not _matches_owned_path(relative, owned):
            continue
        rest, named = FAULT_FEATURE_CFGS[feature].subn("", body)
        if named > 0 and not TEST_CFG.search(rest):
            return True
    return False


def fault_feature_violations(source, features_to_check=None):
    """No default feature and no dependency edge turns any fault feature on."""
    manifest = tomllib.loads(source)
    name = manifest.get("package", {}).get("name") or "workspace"
    found = []
    features = manifest.get("features", {})
    checked = FAULT_FEATURES if features_to_check is None else {k: FAULT_FEATURES[k] for k in features_to_check}
    for fault_name, spec in checked.items():
        files = spec["files"]
        forwards = spec["forwards"]
        if name not in files and fault_name in features:
            owners = " and ".join(sorted(files))
            found.append((1, f"{fault_name} is the feature of {owners} alone: {name}"))
        allowed = forwards.get(name, ())
        for feature, enabled in features.items():
            if feature == fault_name:
                if enabled and tuple(enabled) != allowed:
                    only = ", ".join(allowed) if allowed else "nothing"
                    found.append((1, f"feature {feature} of {name} turns on {enabled}; only {only}"))
            elif any(fault_name in item for item in enabled):
                found.append((1, f"feature {feature} of {name} turns {fault_name} on; it is for tests only"))
    kinds = ("dependencies", "build-dependencies", "dev-dependencies")
    sections = [manifest.get(key, {}) for key in kinds]
    workspace_deps = manifest.get("workspace", {}).get("dependencies", {})
    if isinstance(workspace_deps, dict):
        sections.append(workspace_deps)
    for target in manifest.get("target", {}).values():
        sections.extend(target.get(key, {}) for key in kinds)
    for section in sections:
        for alias, specification in section.items():
            wanted = specification.get("features", []) if isinstance(specification, dict) else []
            for fault_name in checked:
                if any(fault_name in item for item in wanted):
                    found.append((1, f"dependency {alias} of {name} turns {fault_name} on; it is for tests only"))
    return found


# layerfs-project#213: a thread the OS refuses to start must be the call's
# refusal, never a panic. `std::thread::spawn`, a `Scope`'s `spawn` and the
# names they are imported under panic on that refusal; a `Builder` start
# returns it. The rule reads tokens, so a comment or a literal holds no code.
BARE_SPAWN = (
    "bare thread start: it panics when the OS refuses the thread; start a named Builder thread and answer its error"
)
RUST_TOKEN = re.compile(
    r"""
    (?P<space>\s+)
    | (?P<comment>//[^\n]*|/\*(?:[^*]|\*(?!/))*\*/)
    | (?P<raw>(?:br|cr|r)\#*")
    | (?P<string>(?:b|c)?"(?:[^"\\]|\\.)*")
    | (?P<char>(?:b?'(?:[^'\\]|\\x[0-9a-fA-F]{2}|\\u\{[0-9a-fA-F_]+\}|\\.)'))
    | (?P<lifetime>'(?:r\#)?[A-Za-z_]\w*)
    | (?P<number>0[xXbBoO][\da-fA-F_]+(?:[A-Za-z]\w*)?
        |\d[\d_]*(?:\.(?!\.|[A-Za-z_])[\d_]*)?(?:[eE][+-]?[\d_]+)?(?:[A-Za-z]\w*)?)
    | (?P<ident>(?:r\#)?[A-Za-z_]\w*)
    | (?P<punct>::|->|=>|[{}()\[\],;:.#&|!?<>=+\-*/%^~@$\\])
    | (?P<other>.)
    """,
    re.DOTALL | re.VERBOSE,
)
BLOCK_EDGE = re.compile(r"/\*|\*/")
OPENING, CLOSING = "([{", ")]}"
PUNCTUATION = frozenset("{}()[],;:.#&|!?<>=+-*/%^~@$\\") | {"::", "->", "=>"}
ITEM_KEYWORDS = frozenset(
    (
        "async",
        "const",
        "enum",
        "extern",
        "fn",
        "impl",
        "let",
        "macro_rules",
        "mod",
        "pub",
        "static",
        "struct",
        "trait",
        "type",
        "union",
        "unsafe",
        "use",
    )
)
# A bar after any of these opens a closure, not a bitwise or.
BEFORE_CLOSURE = frozenset(
    ("as", "async", "break", "const", "do", "else", "for", "in", "move", "return", "static", "yield")
)
NON_PATH_KEYWORDS = (
    ITEM_KEYWORDS
    | BEFORE_CLOSURE
    | frozenset(("await", "become", "box", "dyn", "if", "loop", "match", "mut", "ref", "try", "where", "while"))
)
LOCAL_ITEM_KEYWORDS = frozenset(("fn", "mod", "struct", "enum", "trait"))
SCOPE_FUNCTIONS = ("scope", "scope_silent")
NON_BINDING_PATTERNS = frozenset(("mut", "ref", "box", "_"))
NON_VALUE_BEFORE = frozenset(
    (
        "::",
        ".",
        "fn",
        "let",
        "mut",
        "ref",
        "struct",
        "enum",
        "trait",
        "type",
        "mod",
        "macro_rules",
        "const",
        "static",
        "crate",
        "pub",
    )
)


def block_comment_end(source, start):
    """Offset just past the block comment nested `/* … */` that starts at `start`."""
    depth = 1
    for match in BLOCK_EDGE.finditer(source, start + 2):
        depth += 1 if match.group() == "/*" else -1
        if depth == 0:
            return match.end()
    return len(source)


def rust_tokens(source, *, paths=False, literals=False):
    """`([token, …], [offset, …])` of Rust code with comments, strings, characters, lifetimes and
    numbers left out: identifiers (a raw one without `r#`) and punctuation, each at the offset
    where it starts. When `literals=True`, string/raw/char/number literals emit `"0"`."""
    tokens, offsets = [], []
    position = 0
    while match := RUST_TOKEN.match(source, position):
        kind = match.lastgroup
        position = match.end()
        if kind == "space":
            continue
        text = match.group()
        if kind == "raw":
            hashes = text.count("#")
            end = source.find('"' + "#" * hashes, position)
            position = len(source) if end == -1 else end + 1 + hashes
            if literals:
                tokens.append("0")
                offsets.append(match.start())
        elif kind == "comment":
            if text.startswith("/*") and "/*" in text[2:]:
                position = block_comment_end(source, match.start())
        elif kind in ("ident", "punct") or (paths and kind == "string" and text.startswith('"/')):
            tokens.append(text.removeprefix("r#"))
            offsets.append(match.start())
        elif literals and kind in ("string", "char", "number"):
            tokens.append("0")
            offsets.append(match.start())
    return tokens, offsets


def matching(tokens, at):
    """Index of the bracket that closes the one at `at`, or `len(tokens)`."""
    depth = 0
    for index in range(at, len(tokens)):
        if tokens[index] in OPENING:
            depth += 1
        elif tokens[index] in CLOSING:
            depth -= 1
            if depth == 0:
                return index
    return len(tokens)


def split_arguments(tokens):
    """The comma-separated parts of a bracket's contents, each at its own depth."""
    parts, depth, start = [], 0, 0
    for index, token in enumerate(tokens):
        if token in OPENING:
            depth += 1
        elif token in CLOSING:
            depth -= 1
        elif token == "," and depth == 0:
            parts.append(tokens[start:index])
            start = index + 1
    parts.append(tokens[start:])
    return parts


def implies_test(tokens):
    """Whether a cfg predicate holds only under `test`: `test`, or `all(…)` with such a part."""
    if tokens == ["test"]:
        return True
    if len(tokens) > 3 and tokens[:2] == ["all", "("] and tokens[-1] == ")":
        return any(implies_test(part) for part in split_arguments(tokens[2:-1]))
    return False


def test_only_attribute(tokens):
    """A `test` or `bench` attribute, or a cfg that implies `test`. `any(test, …)` and `not(test)`
    leave the item reachable from a product build."""
    if TEST_ATTR.match(" ".join(tokens)):
        return True
    return tokens[:1] == ["cfg"] and implies_test(tokens[2:-1])


def item_end(tokens, at, inner):
    """Index past what an attribute describes: its brace-balanced body when it has one, else the
    `;` or `,` that ends it, so `mod name;` takes nothing that follows. An inner attribute
    describes the rest of its enclosing block, or the rest of the file at top level."""
    if inner:
        depth = 0
        for index in range(at, len(tokens)):
            token = tokens[index]
            if token in OPENING:
                depth += 1
            elif token in CLOSING:
                if depth == 0 and token == "}":
                    return index
                depth = max(0, depth - 1)
        return len(tokens)
    depth, item = 0, at < len(tokens) and tokens[at] in ITEM_KEYWORDS
    for index in range(at, len(tokens)):
        token = tokens[index]
        if token == "{":
            if depth == 0:
                return matching(tokens, index) + 1
            depth += 1
        elif token in "([":
            depth += 1
        elif token in ")]":
            depth -= 1
        elif token == "}":
            if depth == 0:
                return index + 1
            depth -= 1
        elif depth == 0 and (token == ";" or (token == "," and not item)):
            return index + 1
    return len(tokens)


def test_only(tokens):
    """`[start, end)` token ranges of what a test-only attribute describes; the other rules still
    read them."""
    ranges, index = [], 0
    while index < len(tokens):
        try:
            index = tokens.index("#", index)
        except ValueError:
            return ranges
        inner = tokens[index + 1 : index + 3] == ["!", "["]
        if not inner and tokens[index + 1 : index + 2] != ["["]:
            index += 1
            continue
        bodies, index = [], index + (3 if inner else 2)
        while True:
            end = matching(tokens, index - 1)
            bodies.append(tokens[index:end])
            if tokens[end + 1 : end + 3] != ["#", "["]:
                break
            index = end + 3
        index = end + 1
        if any(test_only_attribute(body) for body in bodies):
            ranges.append((index, item_end(tokens, index, inner)))
    return ranges


def use_paths(tokens, index):
    """The `use` item whose `use` is at `index`: `([(path segments, alias or None)], index past
    its `;`)`."""
    paths = []

    def branch(at, prefix):
        at += tokens[at] == "::"
        segments = []
        while tokens[at + 1 : at + 2] == ["::"]:
            segments.append(tokens[at])
            at += 2
        if tokens[at] == "{":
            at += 1
            while tokens[at] != "}":
                at = branch(at, prefix + segments)
                at += tokens[at] == ","
            return at + 1
        if tokens[at] == "*":
            paths.append((prefix + segments + ["*"], None))
            return at + 1
        path = prefix + segments + [tokens[at]]
        if tokens[at + 1 : at + 2] == ["as"]:
            paths.append((path, tokens[at + 2]))
            return at + 3
        paths.append((path, None))
        return at + 1

    end = branch(index + 1, [])
    return paths, end + (tokens[end : end + 1] == [";"])


def scope_tree(tokens, raw_ident=None):
    """`(use_items, token_scope, scope_meta)`: parses every `use` once and builds the lexical
    brace-block hierarchy without confusing `use a::{b, c}` braces for blocks."""
    use_map = {}
    uses, index = [], 0
    while index < len(tokens):
        try:
            index = tokens.index("use", index)
        except ValueError:
            break
        if raw_ident is not None and raw_ident[index]:
            index += 1
            continue
        start = index
        try:
            paths, end = use_paths(tokens, start)
        except IndexError:
            break
        uses.append((start, end))
        use_map[start] = (end, paths)
        index = end

    # Scope id 0 is the root file `(0, len(tokens))`, treated as a module scope.
    scopes = [{"start": 0, "end": len(tokens), "parent": None, "parent_mod": None, "is_mod": True}]
    token_scope = [0] * len(tokens)
    stack = [0]
    mod_stack = [0]
    use_entries = []
    index = 0
    while index < len(tokens):
        if index in use_map:
            end, paths = use_map[index]
            token_scope[index:end] = [stack[-1]] * (end - index)
            use_entries.append((index, end, stack[-1], paths))
            index = end
            continue
        token = tokens[index]
        token_scope[index] = stack[-1]
        if token == "{":
            is_mod = (
                index >= 2
                and tokens[index - 2] == "mod"
                and (raw_ident is None or not raw_ident[index - 2])
                and tokens[index - 1] not in PUNCTUATION
            )
            scope_id = len(scopes)
            scopes.append(
                {
                    "start": index + 1,
                    "end": len(tokens),
                    "parent": stack[-1],
                    "parent_mod": mod_stack[-1],
                    "is_mod": is_mod,
                }
            )
            stack.append(scope_id)
            if is_mod:
                mod_stack.append(scope_id)
        elif token == "}" and len(stack) > 1:
            closed = stack.pop()
            scopes[closed]["end"] = index
            if scopes[closed]["is_mod"]:
                mod_stack.pop()
        index += 1
    return uses, use_entries, scopes, token_scope


def collect_local_items(tokens, masked, scopes, token_scope):
    """Per-scope set of local item names (`fn`/`mod`/`struct`/`enum`/`trait`) in each scope."""
    local_items = [set() for _ in scopes]
    for index, token in enumerate(tokens):
        if token in LOCAL_ITEM_KEYWORDS and not masked[index] and index + 1 < len(tokens):
            name = tokens[index + 1]
            if name not in PUNCTUATION:
                local_items[token_scope[index]].add(name)
    return local_items


def resolve_import_path(path, scope_id, scopes, env):
    """Expand leading `self::` / `super::` and two-level `std` / `std::thread` aliases in `env`."""
    cur_scope = scope_id
    cur_mod = scope_id if scopes[scope_id]["is_mod"] else scopes[scope_id]["parent_mod"]
    while path:
        if path[0] == "self":
            cur_scope = cur_mod
            path = path[1:]
        elif path[0] == "super":
            parent_mod = scopes[cur_mod]["parent_mod"]
            if parent_mod is None:
                return None
            cur_scope = parent_mod
            cur_mod = parent_mod
            path = path[1:]
        else:
            break
    if not path:
        return None
    head = path[0]
    cur_env = env[cur_scope]
    if path[:2] == ["std", "thread"]:
        return ("thread", path[2:])
    if path == ["std"]:
        return ("std", [])
    if head in cur_env["std_mods"]:
        if path[1:2] == ["thread"]:
            return ("thread", path[2:])
        if len(path) == 1:
            return ("std", [])
    if head in cur_env["thread_mods"]:
        return ("thread", path[1:])
    if len(path) == 1:
        if head in (cur_env["spawns"] | cur_env["glob_spawns"]) and head not in cur_env["blocked"]:
            return ("thread", ["spawn"])
        scope_target = cur_env["scopes"].get(head) or cur_env["glob_scopes"].get(head)
        if scope_target and head not in cur_env["blocked"]:
            return ("thread", [scope_target])
        if path == ["*"] and cur_scope != scope_id:
            return ("glob", cur_scope)
    return None


def thread_imports(tokens, masked):
    """`(scope_env_by_id, token_scope, [use ranges], scopes)`: resolves `std::thread` modules,
    `spawn` aliases, `scope` aliases, and shadowed non-std imports per lexical scope."""
    uses, use_entries, scopes, token_scope = scope_tree(tokens)
    local_items = collect_local_items(tokens, masked, scopes, token_scope)
    env = [
        {
            "std_mods": set(),
            "thread_mods": set(),
            "spawns": set(),
            "scopes": {},
            "glob_spawns": set(),
            "glob_scopes": {},
            "blocked": set(),
        }
        for _ in scopes
    ]

    changed = True
    while changed:
        changed = False
        for scope_id, info in enumerate(scopes):
            cur = env[scope_id]
            snapshot = (
                frozenset(cur["std_mods"]),
                frozenset(cur["thread_mods"]),
                frozenset(cur["spawns"]),
                frozenset(cur["scopes"].items()),
                frozenset(cur["glob_spawns"]),
                frozenset(cur["glob_scopes"].items()),
                frozenset(cur["blocked"]),
            )
            parent = info["parent"]
            if parent is not None and not info["is_mod"]:
                p = env[parent]
                for field in ("std_mods", "thread_mods", "spawns", "glob_spawns", "blocked"):
                    cur[field].update(p[field])
                cur["scopes"].update(p["scopes"])
                cur["glob_scopes"].update(p["glob_scopes"])
            for item_name in local_items[scope_id]:
                cur["blocked"].add(item_name)
            for start, _end, use_scope, paths in use_entries:
                if use_scope != scope_id or masked[start]:
                    continue
                for raw_path, alias in paths:
                    path = raw_path[:-1] if raw_path[-1:] == ["self"] else raw_path
                    resolved = resolve_import_path(path, scope_id, scopes, env)
                    if resolved is None:
                        bound = alias or (path[-1] if path else None)
                        if bound and bound != "*":
                            cur["blocked"].add(bound)
                        continue
                    kind, rest = resolved
                    if kind == "std":
                        if not rest:
                            cur["std_mods"].add(alias or "std")
                        continue
                    if kind == "glob":
                        src = env[rest]
                        local = local_items[scope_id]
                        for name in (src["spawns"] | src["glob_spawns"]) - src["blocked"]:
                            if name not in local:
                                cur["glob_spawns"].add(name)
                        for name, target in {**src["glob_scopes"], **src["scopes"]}.items():
                            if name not in src["blocked"] and name not in local:
                                cur["glob_scopes"][name] = target
                        for name in src["thread_mods"] - src["blocked"]:
                            if name not in local:
                                cur["thread_mods"].add(name)
                        for name in src["std_mods"] - src["blocked"]:
                            if name not in local:
                                cur["std_mods"].add(name)
                        continue
                    if not rest:
                        name = alias or "thread"
                        cur["thread_mods"].add(name)
                        cur["blocked"].discard(name)
                    elif rest == ["spawn"]:
                        name = alias or "spawn"
                        cur["spawns"].add(name)
                        cur["blocked"].discard(name)
                    elif len(rest) == 1 and rest[0] in SCOPE_FUNCTIONS:
                        name = alias or rest[0]
                        cur["scopes"][name] = rest[0]
                        cur["blocked"].discard(name)
                    elif rest == ["*"]:
                        if "spawn" not in local_items[scope_id]:
                            cur["glob_spawns"].add("spawn")
                        for fn_name in SCOPE_FUNCTIONS:
                            if fn_name not in local_items[scope_id]:
                                cur["glob_scopes"][fn_name] = fn_name
            after = (
                frozenset(cur["std_mods"]),
                frozenset(cur["thread_mods"]),
                frozenset(cur["spawns"]),
                frozenset(cur["scopes"].items()),
                frozenset(cur["glob_spawns"]),
                frozenset(cur["glob_scopes"].items()),
                frozenset(cur["blocked"]),
            )
            if after != snapshot:
                changed = True

    for cur in env:
        cur["spawns"] = (cur["spawns"] | cur["glob_spawns"]) - cur["blocked"]
        for name, target in cur["glob_scopes"].items():
            if name not in cur["blocked"] and name not in cur["scopes"]:
                cur["scopes"][name] = target
        for name in list(cur["scopes"]):
            if name in cur["blocked"]:
                del cur["scopes"][name]
        cur["thread_mods"] -= cur["blocked"]
    return env, token_scope, uses, scopes


def is_root_before(token):
    """Whether `token` cannot precede `::` or `self::`/`super::` as a path receiver."""
    return token is None or (token in PUNCTUATION and token not in ("::", ".")) or token in NON_PATH_KEYWORDS


def module_prefix_scope(tokens, at, cur_scope, scopes):
    """`(target_scope, allow_local_shadows)` for a bare name or `self::` / `super::...` path."""
    if at == 0 or tokens[at - 1] not in NON_VALUE_BEFORE:
        return cur_scope, True
    if tokens[at - 1] != "::":
        return None, False
    cur_mod = cur_scope if scopes[cur_scope]["is_mod"] else scopes[cur_scope]["parent_mod"]
    if at >= 2 and tokens[at - 2] == "self":
        prev = tokens[at - 3] if at >= 3 else None
        return (cur_mod, False) if is_root_before(prev) else (None, False)
    pos = at
    target = cur_mod
    while pos >= 2 and tokens[pos - 1] == "::" and tokens[pos - 2] == "super":
        target = scopes[target]["parent_mod"] if target is not None else None
        if target is None:
            return None, False
        pos -= 2
    if pos < at:
        prev = tokens[pos - 1] if pos >= 1 else None
        return (target, False) if is_root_before(prev) else (None, False)
    return None, False


def called(tokens, at):
    """Whether the function named at `at` is called, plainly or through a turbofish."""
    return tokens[at + 1 : at + 2] == ["("] or tokens[at + 1 : at + 3] == ["::", "<"]


def thread_owned(tokens, at, env, cur_scope, scopes):
    """Whether the path to the function named at `at` is `[::std ::] thread`, or a name
    `std::thread` was imported under, with nothing before it: `tokio::thread::spawn` is another."""

    def token(pos):
        return tokens[pos] if 0 <= pos < len(tokens) else None

    if token(at - 1) != "::" or at < 2:
        return False
    mod_pos = at - 2
    mod_name = tokens[mod_pos]
    cur = env[cur_scope]
    if mod_name == "thread":
        if token(mod_pos - 1) != "::":
            return (mod_pos == 0 or token(mod_pos - 1) not in NON_VALUE_BEFORE) and "thread" not in cur["blocked"]
        if token(mod_pos - 2) == "std" and (token(mod_pos - 3) != "::" or is_root_before(token(mod_pos - 4))):
            return True
        std_alias = token(mod_pos - 2)
        if std_alias and mod_pos >= 2:
            target, _ = module_prefix_scope(tokens, mod_pos - 2, cur_scope, scopes)
            if target is not None and std_alias in env[target]["std_mods"]:
                return True
        target, allow_shadow = module_prefix_scope(tokens, mod_pos, cur_scope, scopes)
        return not allow_shadow and target is not None and "thread" in env[target]["thread_mods"]
    target, _ = module_prefix_scope(tokens, mod_pos, cur_scope, scopes)
    return target is not None and mod_name in env[target]["thread_mods"]


def angle_end(tokens, at):
    """Index past the `>` that closes the `<` at `at`, skipping balanced `()`/`[]`/`{}`."""
    depth, index = 0, at
    while index < len(tokens):
        tok = tokens[index]
        if tok in OPENING:
            index = matching(tokens, index) + 1
            continue
        if tok == "<":
            depth += 1
        elif tok == ">":
            depth -= 1
            if depth == 0:
                return index + 1
        index += 1
    return len(tokens)


def parameter_name(tokens):
    """The name a closure parameter's pattern binds; `None` when it is not a plain one."""
    tokens = [token for token in tokens if token not in ("&", "mut", "ref")]
    return tokens[0] if tokens and tokens[0] not in PUNCTUATION else None


def closure_parameters(tokens, at):
    """`(names, index past the closing bar)` of the closure whose first bar is at `at`: the name
    each top-level parameter binds. `(None, at)` when no closing bar makes it one."""
    index, depth, start = at + 1, 0, at + 1
    if tokens[index : index + 1] == ["|"]:
        return [], index + 1
    while index < len(tokens):
        token = tokens[index]
        if token in OPENING:
            depth += 1
        elif token in CLOSING:
            if depth == 0:
                break
            depth -= 1
        elif depth == 0 and token in (";", "{"):
            break
        elif token == "|" and depth == 0:
            return [parameter_name(part) for part in split_arguments(tokens[start:index])], index + 1
        index += 1
    return None, at


def closure_body(tokens, limit, at):
    """`(start, end)` of the closure body that starts at `at`: its brace-balanced block when `{…}`,
    else the brace-balanced expression up to `,`, `;`, or an unmatched closing bracket before
    `limit`."""
    if tokens[at : at + 1] == ["{"]:
        return at, matching(tokens, at) + 1
    depth = 0
    for index in range(at, limit):
        token = tokens[index]
        if token in OPENING:
            depth += 1
        elif token in CLOSING:
            if depth == 0:
                return at, index
            depth -= 1
        elif depth == 0 and token in (",", ";"):
            return at, index
    return at, limit


def block_start(tokens, at):
    """Index of the `{` of a closure's block, past the return type that starts at `at` (its `->`):
    a comma or const-generic `{ … }` inside `<…>` / `[…]` / `(…)` does not end it."""
    if tokens[at : at + 1] != ["->"]:
        return at
    index = at + 1
    while index < len(tokens):
        tok = tokens[index]
        if tok == "<":
            index = angle_end(tokens, index)
            continue
        if tok in ("(", "["):
            index = matching(tokens, index) + 1
            continue
        if tok == "{":
            return index
        if tok in (")", "]", "}", ";", ","):
            break
        index += 1
    return at


def scope_closure(tokens, at):
    """`(the parameter's name, (start, end) of its body)` when the argument of the call whose
    function name is at `at` is a closure that names its parameter, else `(None, None)`."""
    index = at + 1
    if tokens[index : index + 2] == ["::", "<"]:
        index = angle_end(tokens, index + 1)
    if tokens[index : index + 1] != ["("]:
        return None, None
    limit = matching(tokens, index)
    index += 1
    while tokens[index : index + 1] == ["("]:
        inner_limit = matching(tokens, index)
        limit = min(limit, inner_limit)
        index += 1
    while tokens[index : index + 1] and tokens[index] in ("for", "static", "move"):
        index = angle_end(tokens, index + 1) if tokens[index] == "for" else index + 1
    if tokens[index : index + 1] != ["|"]:
        return None, None
    names, index = closure_parameters(tokens, index)
    if not names or not names[0]:
        return None, None
    return names[0], closure_body(tokens, limit, block_start(tokens, index))


def pattern_binds_name(tokens, name, start, end):
    """Whether `name` appears as a bound variable inside the Rust pattern `tokens[start:end]`."""
    for index in range(start, end):
        if tokens[index] != name:
            continue
        prev = tokens[max(start, index - 1) : index]
        nxt = tokens[index + 1 : min(end, index + 2)]
        if prev != ["::"] and nxt not in (["::"], ["!"], [":"], ["{"], ["("]):
            return True
    return False


def local_shadows(tokens, name, start, end, hide_nested_items=False, *, raw_ident=None):
    """`(shadow_ranges, binding_positions)` where local `let`/`for`/`if let`/`while let`, closures,
    or function parameters bind `name` within `[start, end)`."""
    shadows, bindings = [], set()
    brace_stack = []
    block_ends = {}
    depth = 0
    for index in range(start, end):
        token = tokens[index]
        if token == "{":
            brace_stack.append((index, depth))
            depth += 1
        elif token == "}" and brace_stack and brace_stack[-1][1] == depth - 1:
            depth -= 1
            open_idx, _ = brace_stack.pop()
            block_ends[open_idx] = index
        elif token in OPENING:
            depth += 1
        elif token in CLOSING:
            depth = max(0, depth - 1)

    enclosing = []
    index = start
    while index < end:
        token = tokens[index]
        while enclosing and index >= enclosing[-1]:
            enclosing.pop()
        if token == "{":
            close = block_ends.get(index, end)
            enclosing.append(close)
            index += 1
            continue
        if token in ("fn", "mod", "impl", "trait") and tokens[index + 1 : index + 2] != ["("]:
            if hide_nested_items:
                scan = index + 1
                while scan < end and tokens[scan] not in ("{", ";"):
                    scan += 1
                if scan < end and tokens[scan] == "{":
                    close = block_ends.get(scan, end)
                    shadows.append((scan, close + 1))
                    index = close + 1
                    continue
            elif token == "fn" and index + 1 < end and tokens[index + 1] != "(":
                sig = index + 1
                while sig < end and tokens[sig] not in ("{", ";"):
                    if tokens[sig] == "(":
                        p_close = matching(tokens, sig)
                        for p in range(sig + 1, min(p_close, end)):
                            if tokens[p] == name and tokens[p + 1 : p + 2] == [":"]:
                                bindings.add(p)
                                body = p_close + 1
                                while body < end and tokens[body] not in ("{", ";"):
                                    body += 1
                                if body < end and tokens[body] == "{":
                                    shadows.append((body, block_ends.get(body, end) + 1))
                        sig = p_close + 1
                        continue
                    sig += 1
        if token == "let":
            prev = tokens[index - 1 : index]
            is_cond = prev in (["if"], ["while"])
            pat_start = index + 1
            pat_end = pat_start
            p_depth = 0
            while pat_end < end:
                t = tokens[pat_end]
                if t in OPENING:
                    p_depth += 1
                elif t in CLOSING:
                    if p_depth == 0:
                        break
                    p_depth -= 1
                elif p_depth == 0 and t in ("=", ":", ";"):
                    break
                pat_end += 1
            if pattern_binds_name(tokens, name, pat_start, pat_end):
                for p in range(pat_start, pat_end):
                    if tokens[p] == name:
                        bindings.add(p)
                if is_cond:
                    scan, b_depth = pat_end, 0
                    while scan < end:
                        t = tokens[scan]
                        if t in "([":
                            b_depth += 1
                        elif t in ")]":
                            b_depth -= 1
                        elif t == "{" and b_depth == 0:
                            shadows.append((scan, block_ends.get(scan, end) + 1))
                            break
                        scan += 1
                else:
                    semi, s_depth = pat_end, 0
                    while semi < end:
                        t = tokens[semi]
                        if t in OPENING:
                            s_depth += 1
                        elif t in CLOSING:
                            if s_depth == 0:
                                break
                            s_depth -= 1
                        elif s_depth == 0 and t == ";":
                            outer_end = enclosing[-1] if enclosing else end
                            shadows.append((semi + 1, outer_end))
                            break
                        semi += 1
        elif token == "for" and tokens[index + 1 : index + 2] != ["<"]:
            pat_start = index + 1
            pat_end = pat_start
            p_depth = 0
            while pat_end < end:
                t = tokens[pat_end]
                if t in OPENING:
                    p_depth += 1
                elif t in CLOSING:
                    if p_depth == 0:
                        break
                    p_depth -= 1
                elif p_depth == 0 and t == "in":
                    break
                pat_end += 1
            if pattern_binds_name(tokens, name, pat_start, pat_end):
                for p in range(pat_start, pat_end):
                    if tokens[p] == name:
                        bindings.add(p)
                scan, b_depth = pat_end, 0
                while scan < end:
                    t = tokens[scan]
                    if t in "([":
                        b_depth += 1
                    elif t in ")]":
                        b_depth -= 1
                    elif t == "{" and b_depth == 0:
                        shadows.append((scan, block_ends.get(scan, end) + 1))
                        break
                    scan += 1
        elif token == "|":
            before_idx = index - 1
            is_before_kw = (
                before_idx >= 0
                and not (raw_ident and raw_ident[before_idx])
                and tokens[before_idx] in BEFORE_CLOSURE
            )
            if before_idx < 0 or not (
                tokens[before_idx] in CLOSING or (tokens[before_idx] not in PUNCTUATION and not is_before_kw)
            ):
                names, after = closure_parameters(tokens, index)
                if names and name in names:
                    shadows.append(closure_body(tokens, end, block_start(tokens, after)))
        index += 1
    return shadows, bindings


def scoped_spawns(tokens, masked, parameter, body, *, raw_ident=None):
    """Indexes of the `spawn`s that `parameter`, a `Scope`, starts in `body`; inner closures,
    nested items, or `let`/`for` bindings of the same name are left out."""
    start, end = body
    shadowed, _ = local_shadows(tokens, parameter, start, end, hide_nested_items=True, raw_ident=raw_ident)
    found, index = [], start
    while True:
        try:
            index = tokens.index(parameter, index, end)
        except ValueError:
            return found
        if (
            tokens[index + 1 : index + 3] == [".", "spawn"]
            and called(tokens, index + 2)
            and tokens[max(0, index - 1) : index] != ["."]
            and not masked[index + 2]
            and not any(inside <= index < beyond for inside, beyond in shadowed)
        ):
            found.append(index + 2)
        index += 1


def positions(tokens, name, masked):
    """Indexes of the `name` tokens that are not masked."""
    found, index = [], 0
    while True:
        try:
            index = tokens.index(name, index)
        except ValueError:
            return found
        if not masked[index]:
            found.append(index)
        index += 1


def bare_thread_spawns(source):
    """Line numbers of the thread starts that panic when the OS refuses them: `std::thread::spawn`,
    a `Scope`'s `spawn`, and the names they are imported under."""
    if "spawn" not in source:
        return []
    tokens, offsets = rust_tokens(source)
    raw_ident = [source[off : off + 2] == "r#" for off in offsets]
    masked = bytearray(len(tokens))
    for start, end in test_only(tokens):
        masked[start:end] = b"\1" * (end - start)
    env, token_scope, uses, scopes = thread_imports(tokens, masked)
    for start, end in uses:
        masked[start:end] = b"\1" * (end - start)
    found = []
    # through a path, called or taken as a value: `thread::spawn`, `std::thread::spawn`,
    # `::std::thread::spawn`, a module alias's, and `thread::Scope::spawn`
    for at in positions(tokens, "spawn", masked):
        if tokens[at - 1 : at] != ["::"]:
            continue
        cur_scope = token_scope[at]
        scope_start = tokens[max(0, at - 2) : at] == ["Scope", "::"]
        if thread_owned(tokens, at, env, cur_scope, scopes) or (
            scope_start and thread_owned(tokens, at - 2, env, cur_scope, scopes)
        ):
            found.append(offsets[at])
    # by an imported name (bare or via `self::` / `super::`, called or taken as a value)
    imported_spawns = sorted({name for cur in env for name in cur["spawns"]})
    for name in imported_spawns:
        shadows, bindings = local_shadows(tokens, name, 0, len(tokens), raw_ident=raw_ident)
        for at in positions(tokens, name, masked):
            target, allow_shadow = module_prefix_scope(tokens, at, token_scope[at], scopes)
            if target is None or name not in env[target]["spawns"]:
                continue
            if allow_shadow and (at in bindings or any(inside <= at < beyond for inside, beyond in shadows)):
                continue
            if tokens[at + 1 : at + 2] != [":"]:
                found.append(offsets[at])
    # a `Scope`'s own spawn, on the parameter of `thread::scope`'s closure
    imported_scopes = sorted({name for cur in env for name in cur["scopes"]})
    for name in sorted(set(imported_scopes) | set(SCOPE_FUNCTIONS)):
        scope_shadows = None
        for at in positions(tokens, name, masked):
            if not called(tokens, at):
                continue
            cur_scope = token_scope[at]
            before = tokens[max(0, at - 1) : at]
            threaded = before == ["::"] and thread_owned(tokens, at, env, cur_scope, scopes)
            imported_scope = False
            if not threaded:
                target, allow_shadow = module_prefix_scope(tokens, at, cur_scope, scopes)
                if target is not None and name in env[target]["scopes"]:
                    if not allow_shadow:
                        imported_scope = True
                    else:
                        if scope_shadows is None:
                            scope_shadows = local_shadows(tokens, name, 0, len(tokens), raw_ident=raw_ident)
                        shadows, bindings = scope_shadows
                        imported_scope = at not in bindings and not any(
                            inside <= at < beyond for inside, beyond in shadows
                        )
            if threaded or imported_scope:
                parameter, body = scope_closure(tokens, at)
                if parameter:
                    found.extend(
                        offsets[index] for index in scoped_spawns(tokens, masked, parameter, body, raw_ident=raw_ident)
                    )
    return sorted({source.count("\n", 0, offset) + 1 for offset in found})


# layerfs-project#217: a panic on one of these paths would end the process (a kernel
# request, a daemon or worker connection, a call at a language edge, a Node job), so the
# work of each entry function runs inside `catch_unwind`. An entry is (file, function,
# the calls that must each sit inside a `catch_unwind(...)` argument and nowhere else in
# that function's body, the calls its body must hold to hand the work on, Node binding
# alone).
PANIC_BOUNDARIES = (
    (
        "engine/crates/layerfs-daemon/src/application/connection/workers.rs",
        "serve",
        ("application.connection(",),
        (),
        False,
    ),
    ("engine/crates/layerfs-fuse/src/dispatch/requests.rs", "serve", ("wait(",), (), False),
    ("engine/crates/layerfs-nfs/src/server.rs", "answer", ("dispatch(",), (), False),
    ("engine/crates/layerfs-nfs/src/server.rs", "settle", ("tickets.replied(",), (), False),
    ("control/crates/layerfs-store/src/admin/host_worker/server.rs", "work", ("serve_host_connection(",), (), False),
    (
        "control/crates/layerfs-store/src/admin/host_worker/postgresql_queue.rs",
        "work_postgres",
        ("serve_host_connection(",),
        (),
        False,
    ),
    ("control/crates/layerfs-store/src/admin/host_worker/write_queue.rs", "run_write", ("answer_write(",), (), False),
    ("api/crates/layerfs-api/src/worker/connection.rs", "serve", ("exchange(",), (), False),
    ("api/crates/layerfs-api/src/dispatch/run/call.rs", "call_from", ("scoped(",), (), False),
    (
        "api/crates/layerfs-api/src/dispatch/run/call_json.rs",
        "call_json_with_stop",
        ("run(", "json::print("),
        (),
        False,
    ),
    # `run` is what `call_json_with_stop` guards: it must stay on the guarded call path.
    ("api/crates/layerfs-api/src/dispatch/run/call_json.rs", "run", (), ("call_scoped_with_stop(",), False),
    # `start` guards the call inside its closure `run`: both routes must take that closure.
    (
        "api/crates/layerfs-node/src/call.rs",
        "start",
        ("call_json_cancellable(",),
        ("self.control.submit(run)", ".spawn(run)"),
        True,
    ),
    # clippy's `redundant_closure` makes this `AssertUnwindSafe(job)`, not `|| job()`.
    ("api/crates/layerfs-node/src/control.rs", "run_reserved", ("job(",), (), True),
    # Each helper thread runs one job the same way.
    ("api/crates/layerfs-node/src/control.rs", "run_one", ("job(",), (), True),
)
PANIC_MISSING = "panic boundary: fn {function} is missing or has no block; its work must run inside catch_unwind"
PANIC_ESCAPES = "panic boundary: {call} runs outside catch_unwind in {function}"
PANIC_UNGUARDED = "panic boundary: no catch_unwind argument of {function} runs {call}"
PANIC_UNWIRED = "panic boundary: {function} no longer hands its work on through {call}"


def call_tokens(call):
    """The tokens of a call as the table spells it, such as `tickets.replied(`."""
    return rust_tokens(call)[0]


def occurrences(tokens, sequence, start, end):
    """Indexes in `[start, end)` where the contiguous `sequence` begins."""
    width = len(sequence)
    return [at for at in range(start, end - width + 1) if tokens[at : at + width] == sequence]


def body_brace(tokens, after_params):
    """Index of the `{` opening a function body, skipping any `-> ReturnType` or `where ...`.

    Stops at `;` or `}` at depth 0 so a bodiless declaration never binds a later block.
    """
    index = after_params
    while index < len(tokens):
        token = tokens[index]
        if token == "<":
            index = angle_end(tokens, index)
            continue
        if token in ("(", "["):
            index = matching(tokens, index) + 1
            continue
        if token == "{":
            return index
        if token in (";", "}"):
            return after_params
        index += 1
    return after_params


def function_bodies(tokens, name, masked):
    """`(definition, brace, index past its closing brace)` of each `fn name` outside test-only
    items, past its generic parameters, return type and `where` clause; a declaration without a
    block has none."""
    bodies = []
    for at in positions(tokens, name, masked):
        if tokens[at - 1 : at] != ["fn"]:
            continue
        after = angle_end(tokens, at + 1) if tokens[at + 1 : at + 2] == ["<"] else at + 1
        if tokens[after : after + 1] == ["("]:
            brace = body_brace(tokens, matching(tokens, after) + 1)
            if tokens[brace : brace + 1] == ["{"]:
                bodies.append((at, brace, matching(tokens, brace) + 1))
    return bodies


def _is_kw(tokens, raw_ident, idx, kw):
    return 0 <= idx < len(tokens) and not raw_ident[idx] and tokens[idx] == kw


def _is_kw_in(tokens, raw_ident, idx, kws):
    return 0 <= idx < len(tokens) and not raw_ident[idx] and tokens[idx] in kws


def _is_root_at(tokens, raw_ident, pos):
    if pos < 0:
        return True
    if raw_ident[pos]:
        return False
    tok = tokens[pos]
    return (tok in PUNCTUATION and tok not in ("::", ".")) or tok in NON_PATH_KEYWORDS


def _direct_block_is_impl_or_trait(tokens, raw_ident, scopes, sc):
    """True only when `sc` itself is directly opened by an `impl` or `trait` header."""
    if sc == 0:
        return False
    brace = scopes[sc]["start"] - 1
    parent_sc = scopes[sc]["parent"]
    pos = scopes[parent_sc]["start"] if parent_sc is not None else 0
    header = []
    while pos < brace:
        tok = tokens[pos]
        if tok == "<" and any(t in ("impl", "trait") and not r for t, r in header):
            after = angle_end(tokens, pos)
            if after > brace:
                return False
            pos = after
            continue
        if tok in ("(", "["):
            after = matching(tokens, pos) + 1
            if after > brace:
                return False
            pos = after
            continue
        if tok == "{":
            after = matching(tokens, pos) + 1
            if after > brace:
                return False
            pos = after
            header.clear()
            continue
        if tok == ";":
            pos += 1
            header.clear()
            continue
        header.append((tok, raw_ident[pos]))
        pos += 1
    i = 0
    while i < len(header):
        tok, is_raw = header[i]
        if not is_raw and tok == "#":
            i += 2 if i + 1 < len(header) and header[i + 1] == ("!", False) else 1
            continue
        if not is_raw and tok in ("pub", "unsafe", "async", "const", "default", "auto"):
            i += 1
            continue
        return not is_raw and tok in ("impl", "trait")
    return False


def _direct_block_is_extern(tokens, raw_ident, scopes, sc):
    """True when `sc` is a foreign-item `[unsafe] extern [abi] { ... }` block."""
    if sc == 0:
        return False
    prev = scopes[sc]["start"] - 2
    if prev >= 0 and tokens[prev] == "0":
        prev -= 1
    return _is_kw(tokens, raw_ident, prev, "extern")


def _trim_type_annotation(part):
    depth = 0
    for i, tok in enumerate(part):
        if tok in OPENING:
            depth += 1
        elif tok in CLOSING:
            depth = max(0, depth - 1)
        elif depth == 0 and tok == ":":
            return part[:i]
    return part


def _panic_fn_param_patterns(tokens, masked, raw_ident=None):
    """Map body-opening brace index -> list of parameter pattern token slices for every `fn`."""
    params_by_brace = {}
    for at, tok in enumerate(tokens):
        if masked[at] or (raw_ident is not None and raw_ident[at]) or tok != "fn":
            continue
        pos = at + 1
        if pos >= len(tokens) or tokens[pos] == "(":
            continue
        pos += 1
        if tokens[pos : pos + 1] == ["<"]:
            pos = angle_end(tokens, pos)
        if tokens[pos : pos + 1] != ["("]:
            continue
        p_close = matching(tokens, pos)
        brace = body_brace(tokens, p_close + 1)
        if tokens[brace : brace + 1] != ["{"]:
            continue
        raw_params = [p for p in split_arguments(tokens[pos + 1 : p_close]) if p]
        params_by_brace[brace] = [_trim_type_annotation(p) for p in raw_params]
    return params_by_brace


def _skip_pattern_to(tokens, raw_ident, pos, stop_kw=None, stop_punct=()):
    """Advance from `pos` past a balanced pattern until a depth-0 `stop_punct` or `stop_kw`."""
    n = len(tokens)
    depth = 0
    while pos < n:
        t = tokens[pos]
        if t in OPENING:
            depth += 1
        elif t in CLOSING:
            if depth == 0:
                return pos
            depth -= 1
        elif depth == 0 and (t in stop_punct or (stop_kw is not None and _is_kw(tokens, raw_ident, pos, stop_kw))):
            return pos
        pos += 1
    return pos


def _skip_type(tokens, raw_ident, pos):
    """Advance past a Rust type expression after `as` without consuming a trailing `+`."""
    n = len(tokens)
    while pos < n:
        tok = tokens[pos]
        if tok in ("&", "*"):
            pos += 1
            if _is_kw_in(tokens, raw_ident, pos, ("mut", "const", "raw")):
                pos += 1
            continue
        if _is_kw(tokens, raw_ident, pos, "for") and tokens[pos + 1 : pos + 2] == ["<"]:
            pos = angle_end(tokens, pos + 1)
            continue
        if _is_kw_in(tokens, raw_ident, pos, ("dyn", "impl", "unsafe")):
            pos += 1
            continue
        if _is_kw(tokens, raw_ident, pos, "extern"):
            pos += 1
            if pos < n and tokens[pos] == "0":
                pos += 1
            continue
        break
    if pos >= n:
        return pos
    tok = tokens[pos]
    if _is_kw(tokens, raw_ident, pos, "fn"):
        pos += 1
        if tokens[pos : pos + 1] == ["("]:
            pos = matching(tokens, pos) + 1
        if tokens[pos : pos + 1] == ["->"]:
            pos = _skip_type(tokens, raw_ident, pos + 1)
        return pos
    if tok == "!":
        return pos + 1
    if tok in ("(", "["):
        return matching(tokens, pos) + 1
    if tok == "?":
        pos += 1
    if pos < n and tokens[pos] == "<":
        pos = angle_end(tokens, pos)
    if pos < n and tokens[pos] == "::":
        pos += 1
    while pos < n:
        tok = tokens[pos]
        if tok in PUNCTUATION:
            break
        pos += 1
        if tokens[pos : pos + 2] == ["::", "<"]:
            pos = angle_end(tokens, pos + 1)
        elif tokens[pos : pos + 1] == ["<"]:
            pos = angle_end(tokens, pos)
        elif tokens[pos : pos + 1] == ["("]:
            pos = matching(tokens, pos) + 1
            if tokens[pos : pos + 1] == ["->"]:
                pos = _skip_type(tokens, raw_ident, pos + 1)
        if tokens[pos : pos + 1] == ["::"]:
            pos += 1
            continue
        break
    return pos


def _consume_block_expr(tokens, raw_ident, pos, offsets=None):
    """If `pos` starts a block-headed Rust expression, return index past its closing `}`, else None."""
    n = len(tokens)
    while pos < n:
        if tokens[pos] == "#" and tokens[pos + 1 : pos + 2] == ["["]:
            pos = matching(tokens, pos + 1) + 1
        elif tokens[pos] == ":":
            pos += 1
        else:
            break
    if pos >= n:
        return None
    if tokens[pos] == "{":
        return matching(tokens, pos) + 1
    if _is_kw(tokens, raw_ident, pos, "if"):
        cur = pos
        while True:
            brace = _skip_head_expr(tokens, raw_ident, cur + 1, allow_let=True, offsets=offsets)
            if brace >= n or tokens[brace] != "{":
                return None
            cur = matching(tokens, brace) + 1
            if _is_kw(tokens, raw_ident, cur, "else"):
                if _is_kw(tokens, raw_ident, cur + 1, "if"):
                    cur += 1
                    continue
                if tokens[cur + 1 : cur + 2] == ["{"]:
                    return matching(tokens, cur + 1) + 1
                return cur
            return cur
    if _is_kw(tokens, raw_ident, pos, "match"):
        brace = _skip_head_expr(tokens, raw_ident, pos + 1, allow_let=False, offsets=offsets)
        return matching(tokens, brace) + 1 if brace < n and tokens[brace] == "{" else None
    if _is_kw(tokens, raw_ident, pos, "while"):
        brace = _skip_head_expr(tokens, raw_ident, pos + 1, allow_let=True, offsets=offsets)
        return matching(tokens, brace) + 1 if brace < n and tokens[brace] == "{" else None
    if _is_kw(tokens, raw_ident, pos, "for"):
        p_end = _skip_pattern_to(tokens, raw_ident, pos + 1, stop_kw="in", stop_punct=(";",))
        if not _is_kw(tokens, raw_ident, p_end, "in"):
            return None
        brace = _skip_head_expr(tokens, raw_ident, p_end + 1, allow_let=False, offsets=offsets)
        return matching(tokens, brace) + 1 if brace < n and tokens[brace] == "{" else None
    if _is_kw_in(tokens, raw_ident, pos, ("loop", "unsafe", "const", "try")):
        return matching(tokens, pos + 1) + 1 if tokens[pos + 1 : pos + 2] == ["{"] else None
    if _is_kw(tokens, raw_ident, pos, "async"):
        nxt = pos + 1
        if _is_kw(tokens, raw_ident, nxt, "move"):
            nxt += 1
        return matching(tokens, nxt) + 1 if tokens[nxt : nxt + 1] == ["{"] else None
    return None


def _tokens_adjacent(offsets, pos, count=2):
    return (
        offsets is None
        or (pos + count <= len(offsets) and all(offsets[pos + k] == offsets[pos] + k for k in range(1, count)))
    )


def _skip_head_expr(tokens, raw_ident, pos, allow_let=False, stop_and_and=False, offsets=None):
    """Advance across an `if`/`while`/`match`/`for` header expression (NO_STRUCT_LITERAL)
    and return the index of its body-opening `{` (or stopping token)."""
    n = len(tokens)
    expect_operand = True
    if allow_let and _is_kw(tokens, raw_ident, pos, "let"):
        pos = _skip_pattern_to(tokens, raw_ident, pos + 1, stop_punct=("=", ";"))
        if pos < n and tokens[pos] == "=":
            pos += 1
    while pos < n:
        tok = tokens[pos]
        if expect_operand:
            if tok == "#" and tokens[pos + 1 : pos + 2] == ["["]:
                pos = matching(tokens, pos + 1) + 1
                continue
            if tok == ":":
                pos += 1
                continue
            if tok in ("{", "(", "["):
                pos = matching(tokens, pos) + 1
                expect_operand = False
                continue
            if tok == "<":
                pos = angle_end(tokens, pos)
                continue
            if tok in (";", "}", ")", "]", "=>"):
                return pos
            if (
                pos > 0
                and tokens[pos - 1] == "&"
                and _is_kw(tokens, raw_ident, pos, "raw")
                and _is_kw_in(tokens, raw_ident, pos + 1, ("const", "mut"))
            ):
                pos += 2
                continue
            if _is_kw_in(
                tokens, raw_ident, pos, ("if", "match", "while", "for", "loop", "unsafe", "const", "try", "async")
            ):
                blk_end = _consume_block_expr(tokens, raw_ident, pos, offsets=offsets)
                if blk_end is not None:
                    pos = blk_end
                    expect_operand = False
                    continue
            if _is_kw_in(tokens, raw_ident, pos, ("static", "move", "async")):
                pos += 1
                continue
            if tok == "|":
                c_end = _skip_pattern_to(tokens, raw_ident, pos + 1, stop_punct=("|", ";", "{"))
                if c_end < n and tokens[c_end] == "|":
                    after = c_end + 1
                    b_start = block_start(tokens, after)
                    if b_start < n and tokens[b_start] == "{":
                        pos = matching(tokens, b_start) + 1
                        expect_operand = False
                    else:
                        pos = after
                        expect_operand = True
                    continue
                pos = c_end + 1
                continue
            if _is_kw(tokens, raw_ident, pos, "continue"):
                pos += 1
                expect_operand = False
                continue
            if _is_kw(tokens, raw_ident, pos, "break"):
                pos += 1
                expect_operand = tokens[pos : pos + 1] != ["{"]
                continue
            if tokens[pos : pos + 3] == [".", ".", "="] and _tokens_adjacent(offsets, pos, 3):
                pos += 3
                continue
            if tokens[pos : pos + 2] == [".", "."] and _tokens_adjacent(offsets, pos, 2):
                pos += 2
                expect_operand = tokens[pos : pos + 1] != ["{"]
                continue
            if _is_kw_in(tokens, raw_ident, pos, ("return", "yield", "mut", "ref", "box")) or tok in (
                "&",
                "*",
                "!",
                "-",
                "+",
                ".",
                "::",
            ):
                pos += 1
                continue
            pos += 1
            expect_operand = False
        else:
            if tok == "{":
                return pos
            if tok in (";", ",", "}", ")", "]", "=>"):
                return pos
            if stop_and_and and tokens[pos : pos + 2] == ["&", "&"] and _tokens_adjacent(offsets, pos, 2):
                return pos
            if tok == "!":
                if tokens[pos + 1 : pos + 2] in (["("], ["["], ["{"]):
                    pos = matching(tokens, pos + 1) + 1
                else:
                    pos += 1
                continue
            if tok in ("(", "["):
                pos = matching(tokens, pos) + 1
                continue
            if tok == "?":
                pos += 1
                continue
            if _is_kw(tokens, raw_ident, pos, "as"):
                pos = _skip_type(tokens, raw_ident, pos + 1)
                continue
            if tok == "::":
                pos += 1
                if pos < n and tokens[pos] == "<":
                    pos = angle_end(tokens, pos)
                else:
                    expect_operand = True
                continue
            if tok == "." and tokens[pos + 1 : pos + 2] != ["."]:
                pos += 1
                if pos < n and tokens[pos] not in PUNCTUATION:
                    pos += 1
                continue
            if (
                allow_let
                and tokens[pos : pos + 2] == ["&", "&"]
                and _tokens_adjacent(offsets, pos, 2)
                and _is_kw(tokens, raw_ident, pos + 2, "let")
            ):
                pos = _skip_pattern_to(tokens, raw_ident, pos + 3, stop_punct=("=", ";"))
                if pos < n and tokens[pos] == "=":
                    pos += 1
                expect_operand = True
                continue
            if tokens[pos : pos + 3] in (["<", "<", "="], [">", ">", "="], [".", ".", "="]) and _tokens_adjacent(
                offsets, pos, 3
            ):
                pos += 3
                expect_operand = True
                continue
            if tokens[pos : pos + 2] == [".", "."] and _tokens_adjacent(offsets, pos, 2):
                pos += 2
                expect_operand = tokens[pos : pos + 1] != ["{"]
                continue
            if _tokens_adjacent(offsets, pos, 2) and (
                tokens[pos : pos + 2]
                in (
                    ["|", "|"],
                    ["&", "&"],
                    ["<", "<"],
                    [">", ">"],
                    ["<", "="],
                    [">", "="],
                    ["=", "="],
                    ["!", "="],
                )
                or (pos + 1 < n and tokens[pos + 1] == "=" and tok in ("+", "-", "*", "/", "%", "&", "|", "^"))
            ):
                pos += 2
                expect_operand = True
                continue
            if tok in PUNCTUATION:
                pos += 1
                expect_operand = True
                continue
            return pos
    return pos


def _is_value_shadowed_at(
    tokens, at, name, token_scope, scopes, params_by_brace, end_limit, raw_ident=None, offsets=None
):
    """True if `name` is shadowed at token `at` by a `fn` param, `let`/`if let`/`while let`,
    `for`, closure param, or `match` arm pattern in any enclosing non-module scope."""
    if raw_ident is None:
        raw_ident = [False] * len(tokens)
    # Check enclosing fn parameter lists across all non-mod ancestor scopes.
    cur = token_scope[at]
    while cur is not None:
        if cur != 0:
            brace = scopes[cur]["start"] - 1
            for pat in params_by_brace.get(brace, ()):
                if pattern_binds_name(pat, name, 0, len(pat)):
                    return True
        if scopes[cur]["is_mod"]:
            break
        cur = scopes[cur]["parent"]
    # Collect enclosing non-mod scopes up to the innermost enclosing item/mod boundary.
    chain = []
    cur = token_scope[at]
    while cur is not None:
        chain.append(cur)
        if scopes[cur]["is_mod"]:
            break
        cur = scopes[cur]["parent"]
    block_starts = {scopes[s]["start"] - 1: scopes[s]["end"] for s in chain if s != 0}
    root_start = scopes[chain[-1]]["start"]
    limit = min(at, end_limit)
    head_spans = []
    arm_end_by_arrow = {}
    for k in range(root_start, limit):
        if _is_kw_in(tokens, raw_ident, k, ("if", "while")):
            head_spans.append((k + 1, _skip_head_expr(tokens, raw_ident, k + 1, allow_let=True, offsets=offsets)))
        elif _is_kw(tokens, raw_ident, k, "for") and tokens[k + 1 : k + 2] != ["<"]:
            pe = _skip_pattern_to(tokens, raw_ident, k + 1, stop_kw="in", stop_punct=(";",))
            if _is_kw(tokens, raw_ident, pe, "in"):
                head_spans.append(
                    (pe + 1, _skip_head_expr(tokens, raw_ident, pe + 1, allow_let=False, offsets=offsets))
                )
        elif _is_kw(tokens, raw_ident, k, "match"):
            m_open = _skip_head_expr(tokens, raw_ident, k + 1, allow_let=False, offsets=offsets)
            head_spans.append((k + 1, m_open))
            if m_open < len(tokens) and tokens[m_open] == "{":
                m_close = matching(tokens, m_open)
                if m_open < at < m_close:
                    pos = m_open + 1
                    while pos < m_close:
                        while pos < m_close and tokens[pos] == "#" and tokens[pos + 1 : pos + 2] == ["["]:
                            pos = matching(tokens, pos + 1) + 1
                        pat_start = pos
                        guard_start = None
                        arrow = pos
                        while arrow < m_close:
                            t = tokens[arrow]
                            if t in OPENING:
                                arrow = matching(tokens, arrow) + 1
                                continue
                            if guard_start is None and _is_kw(tokens, raw_ident, arrow, "if"):
                                guard_start = arrow
                            if t == "=>":
                                break
                            arrow += 1
                        if arrow >= m_close:
                            break
                        pat = tokens[pat_start : (arrow if guard_start is None else guard_start)]
                        scope_lo = arrow + 1 if guard_start is None else guard_start
                        blk_end = _consume_block_expr(tokens, raw_ident, arrow + 1, offsets=offsets)
                        if blk_end is not None:
                            blk_end = min(blk_end, m_close)
                            if blk_end >= m_close:
                                arm_end, next_pos = m_close, m_close
                            elif tokens[blk_end] == ",":
                                arm_end, next_pos = blk_end, blk_end + 1
                            else:
                                look = blk_end
                                while look < m_close:
                                    t = tokens[look]
                                    if t in OPENING:
                                        look = matching(tokens, look) + 1
                                        continue
                                    if t in (",", "=>"):
                                        break
                                    look += 1
                                if look < m_close and tokens[look] == "=>":
                                    arm_end, next_pos = blk_end, blk_end
                                else:
                                    arm_end, next_pos = look, look + 1
                        else:
                            look = arrow + 1
                            while look < m_close:
                                t = tokens[look]
                                if t in OPENING:
                                    look = matching(tokens, look) + 1
                                    continue
                                if t == ",":
                                    break
                                look += 1
                            arm_end, next_pos = look, look + 1
                        arm_end_by_arrow[arrow] = arm_end
                        if pattern_binds_name(pat, name, 0, len(pat)) and scope_lo <= at < arm_end:
                            return True
                        pos = next_pos

    idx = root_start
    while idx < limit:
        tok = tokens[idx]
        if _is_kw(tokens, raw_ident, idx, "let"):
            is_cond = _is_kw_in(tokens, raw_ident, idx - 1, ("if", "while")) or (
                idx >= 2 and tokens[idx - 2 : idx] == ["&", "&"] and _tokens_adjacent(offsets, idx - 2, 2)
            )
            p_start = idx + 1
            p_end = _skip_pattern_to(tokens, raw_ident, p_start, stop_punct=("=", ":", ";"))
            if pattern_binds_name(tokens, name, p_start, p_end):
                if is_cond:
                    if tokens[p_end : p_end + 1] == ["="]:
                        rhs_end = _skip_head_expr(
                            tokens, raw_ident, p_end + 1, allow_let=False, stop_and_and=True, offsets=offsets
                        )
                        head_end = _skip_head_expr(tokens, raw_ident, p_end + 1, allow_let=True, offsets=offsets)
                        if head_end < len(tokens) and tokens[head_end] == "{":
                            if rhs_end <= at < block_starts.get(head_end, matching(tokens, head_end)):
                                return True
                        elif head_end in arm_end_by_arrow and rhs_end <= at < arm_end_by_arrow[head_end]:
                            return True
                else:
                    semi = _skip_pattern_to(tokens, raw_ident, p_end, stop_punct=(";",))
                    if semi < len(tokens) and tokens[semi] == ";":
                        sc = token_scope[idx]
                        if semi < at < scopes[sc]["end"]:
                            return True
        elif _is_kw(tokens, raw_ident, idx, "for") and tokens[idx + 1 : idx + 2] != ["<"]:
            p_start = idx + 1
            p_end = _skip_pattern_to(tokens, raw_ident, p_start, stop_kw="in", stop_punct=(";",))
            if _is_kw(tokens, raw_ident, p_end, "in") and pattern_binds_name(tokens, name, p_start, p_end):
                brace = _skip_head_expr(tokens, raw_ident, p_end + 1, allow_let=False, offsets=offsets)
                if brace < len(tokens) and tokens[brace] == "{" and brace < at < matching(tokens, brace):
                    return True
        elif tok == "|":
            before_idx = idx - 1
            is_before_kw = (
                before_idx >= 0
                and not raw_ident[before_idx]
                and (tokens[before_idx] in BEFORE_CLOSURE or tokens[before_idx] in ("box", "if", "match", "while"))
            )
            if before_idx < 0 or not (
                tokens[before_idx] in CLOSING or (tokens[before_idx] not in PUNCTUATION and not is_before_kw)
            ):
                # Parse raw closure parameter slices so destructuring like `|(catch_unwind,)|` works.
                c_end = _skip_pattern_to(tokens, raw_ident, idx + 1, stop_punct=("|", ";", "{"))
                if c_end < len(tokens) and tokens[c_end] == "|":
                    raw_c = [p for p in split_arguments(tokens[idx + 1 : c_end]) if p]
                    if any(
                        pattern_binds_name(trimmed, name, 0, len(trimmed))
                        for p in raw_c
                        for trimmed in (_trim_type_annotation(p),)
                    ):
                        b_start = block_start(tokens, c_end + 1)
                        body_lo, body_hi = closure_body(tokens, len(tokens), b_start)
                        if b_start < len(tokens) and tokens[b_start] != "{":
                            for h_lo, h_end in head_spans:
                                if h_lo <= idx < h_end:
                                    body_hi = min(body_hi, h_end)
                        if body_lo <= at < body_hi:
                            return True
        idx += 1
    return False


def _is_extern_blocked(scopes, extern_blocked, use_sc, root_name):
    lo, hi = scopes[use_sc]["start"], scopes[use_sc]["end"]
    return any(scopes[anc]["start"] <= lo and hi <= scopes[anc]["end"] for anc in extern_blocked.get(root_name, ()))


def _resolve_expr_mod_prefix(tokens, raw_ident, ident_pos, sc, scopes):
    """`(target_scope, via_self_or_super)` for an expression module prefix before `ident_pos`."""
    if ident_pos == 0 or tokens[ident_pos - 1] != "::":
        return (sc, False) if _is_root_at(tokens, raw_ident, ident_pos - 1) else (None, False)
    cur_mod = sc if scopes[sc]["is_mod"] else scopes[sc]["parent_mod"]
    if ident_pos >= 2 and _is_kw(tokens, raw_ident, ident_pos - 2, "self"):
        return (cur_mod, True) if _is_root_at(tokens, raw_ident, ident_pos - 3) else (None, False)
    pos = ident_pos
    target = cur_mod
    while pos >= 2 and tokens[pos - 1] == "::" and _is_kw(tokens, raw_ident, pos - 2, "super"):
        target = scopes[target]["parent_mod"] if target is not None else None
        if target is None:
            return None, False
        pos -= 2
    if pos < ident_pos and _is_root_at(tokens, raw_ident, pos - 1):
        return target, True
    return None, False


def _panic_scope_env(tokens, masked, raw_ident=None, offsets=None):
    """Per-scope two-namespace + module-boundary model for catch_unwind and AssertUnwindSafe."""
    if raw_ident is None:
        raw_ident = [False] * len(tokens)
    _, use_entries, scopes, token_scope = scope_tree(tokens, raw_ident=raw_ident)
    params_by_brace = _panic_fn_param_patterns(tokens, masked, raw_ident=raw_ident)
    is_impl_or_trait = [_direct_block_is_impl_or_trait(tokens, raw_ident, scopes, s) for s in range(len(scopes))]
    is_extern_block = [_direct_block_is_extern(tokens, raw_ident, scopes, s) for s in range(len(scopes))]
    local_type_defs = [set() for _ in scopes]
    local_val_defs = [set() for _ in scopes]
    extern_blocked = {"std": set(), "core": set()}
    in_generic_params = bytearray(len(tokens))
    for idx, tok in enumerate(tokens):
        if masked[idx] or raw_ident[idx]:
            continue
        lt = None
        if tok in ("impl", "for") and tokens[idx + 1 : idx + 2] == ["<"]:
            lt = idx + 1
        elif (
            tok in ("fn", "struct", "enum", "union", "type", "trait")
            and idx + 2 < len(tokens)
            and tokens[idx + 1] not in PUNCTUATION
            and tokens[idx + 2] == "<"
        ):
            lt = idx + 2
        if lt is not None:
            end = angle_end(tokens, lt)
            k = lt + 1
            while k < end - 1:
                if tokens[k] == "{":
                    k = matching(tokens, k) + 1
                else:
                    in_generic_params[k] = 1
                    k += 1

    for index, token in enumerate(tokens):
        if masked[index] or raw_ident[index] or in_generic_params[index]:
            continue
        sc = token_scope[index]
        def_sc = scopes[sc]["parent"] if is_extern_block[sc] and scopes[sc]["parent"] is not None else sc
        if token in ("mod", "struct", "enum", "type", "trait", "union") and index + 1 < len(tokens):
            name = tokens[index + 1]
            if name not in PUNCTUATION:
                if token == "type" and is_impl_or_trait[def_sc]:
                    continue
                local_type_defs[def_sc].add(name)
                if token == "struct":
                    pos = index + 2
                    if tokens[pos : pos + 1] == ["<"]:
                        pos = angle_end(tokens, pos)
                    if tokens[pos : pos + 1] == ["("]:
                        is_val_struct = True
                    elif tokens[pos : pos + 1] == ["{"]:
                        is_val_struct = False
                    elif tokens[pos : pos + 1] == [";"]:
                        is_val_struct = True
                    else:
                        end_b = body_brace(tokens, pos)
                        is_val_struct = tokens[end_b : end_b + 1] != ["{"]
                    if is_val_struct:
                        local_val_defs[def_sc].add(name)
        elif token == "fn" and index + 1 < len(tokens):
            name = tokens[index + 1]
            if name not in PUNCTUATION and not is_impl_or_trait[def_sc]:
                local_val_defs[def_sc].add(name)
        elif token in ("const", "static") and index + 1 < len(tokens):
            prev_ok = (
                index == 0
                or tokens[index - 1] in (";", "{", "}", "]", ")")
                or _is_kw_in(tokens, raw_ident, index - 1, ("pub", "default", "safe", "unsafe"))
            )
            nxt = index + 1
            if token == "static" and _is_kw(tokens, raw_ident, nxt, "mut") and nxt + 1 < len(tokens):
                nxt += 1
            name = tokens[nxt]
            if (
                prev_ok
                and name not in PUNCTUATION
                and tokens[nxt + 1 : nxt + 2] == [":"]
                and not (token == "const" and is_impl_or_trait[def_sc])
            ):
                local_val_defs[def_sc].add(name)
        elif token == "extern" and _is_kw(tokens, raw_ident, index + 1, "crate") and index + 2 < len(tokens):
            src = tokens[index + 2]
            if _is_kw(tokens, raw_ident, index + 3, "as") and index + 4 < len(tokens):
                bound = tokens[index + 4]
            else:
                bound = src
            if not (src == bound and bound in ("std", "core")):
                local_type_defs[def_sc].add(bound)
                if def_sc == 0 and bound in ("std", "core"):
                    extern_blocked[bound].add(0)

    def fresh_state():
        return {
            "type_blocked": set(),
            "val_blocked": set(),
            "std_panic_aliases": set(),
            "core_panic_aliases": set(),
            "cu_trusted": False,
            "aus_trusted": False,
            "has_alien_glob": False,
        }

    env = [fresh_state() for _ in scopes]
    uses_by_scope = [[] for _ in scopes]
    for start, _end, sc, paths in use_entries:
        if masked[start]:
            continue
        is_abs = tokens[start + 1 : start + 2] == ["::"]
        uses_by_scope[sc].append((is_abs, paths))

    def snapshot(st):
        return (
            frozenset(st["type_blocked"]),
            frozenset(st["val_blocked"]),
            frozenset(st["std_panic_aliases"]),
            frozenset(st["core_panic_aliases"]),
            st["cu_trusted"],
            st["aus_trusted"],
            st["has_alien_glob"],
        )

    def apply_local_defs(sc, st):
        for name in local_type_defs[sc]:
            st["type_blocked"].add(name)
            st["std_panic_aliases"].discard(name)
            st["core_panic_aliases"].discard(name)
        for name in local_val_defs[sc]:
            st["val_blocked"].add(name)
            if name == "catch_unwind":
                st["cu_trusted"] = False
            elif name == "AssertUnwindSafe":
                st["aus_trusted"] = False

    def resolve_self_super_target(sc, info, path):
        cur_mod = sc if info["is_mod"] else info["parent_mod"]
        pos = 0
        target = cur_mod
        while pos < len(path) and target is not None:
            if path[pos] == "self":
                pos += 1
            elif path[pos] == "super":
                target = scopes[target]["parent_mod"]
                pos += 1
            else:
                break
        return target, path[pos:]

    def trusted_self_super_kind(sc, info, path, bound):
        target, rest = resolve_self_super_target(sc, info, path)
        if target is None or len(rest) not in (1, 2):
            return None
        tgt = env[target]
        if tgt["has_alien_glob"]:
            return None
        src_name = rest[0]
        if len(rest) == 2:
            if src_name in tgt["type_blocked"]:
                return None
            item = rest[1]
            if item == "catch_unwind" and bound == "catch_unwind" and src_name in tgt["std_panic_aliases"]:
                return "cu"
            if (
                item == "AssertUnwindSafe"
                and bound == "AssertUnwindSafe"
                and (src_name in tgt["std_panic_aliases"] or src_name in tgt["core_panic_aliases"])
            ):
                return "aus"
            return None
        if (
            src_name == "catch_unwind"
            and bound == "catch_unwind"
            and tgt["cu_trusted"]
            and src_name not in tgt["val_blocked"]
        ):
            return "cu"
        if (
            src_name == "AssertUnwindSafe"
            and bound == "AssertUnwindSafe"
            and tgt["aus_trusted"]
            and src_name not in tgt["val_blocked"]
        ):
            return "aus"
        if bound not in ("std", "core", "catch_unwind", "AssertUnwindSafe") and src_name not in tgt["type_blocked"]:
            if src_name in tgt["std_panic_aliases"]:
                return "std_panic"
            if src_name in tgt["core_panic_aliases"]:
                return "core_panic"
        return None

    for _ in range(len(scopes) + 4):
        changed = False
        for sc, info in enumerate(scopes):
            old = snapshot(env[sc])
            st = fresh_state()
            parent = info["parent"]
            if parent is not None and not info["is_mod"]:
                p = env[parent]
                st["type_blocked"] = set(p["type_blocked"])
                st["val_blocked"] = set(p["val_blocked"])
                st["std_panic_aliases"] = set(p["std_panic_aliases"])
                st["core_panic_aliases"] = set(p["core_panic_aliases"])
                st["cu_trusted"] = p["cu_trusted"]
                st["aus_trusted"] = p["aus_trusted"]
                st["has_alien_glob"] = p["has_alien_glob"]
            apply_local_defs(sc, st)

            # Partition globs and explicit uses, and collect ALL same-scope shadows first
            # (including untrusted self::/super:: paths and rebinding aliases) so evaluation
            # is independent of `use` declaration order.
            super_globs = []
            alien_globs = []
            panic_globs = []
            explicit_uses = []
            deferred_mod_aliases = []
            deferred_alias_uses = []
            shadowed_type_here = set(local_type_defs[sc])
            shadowed_val_here = set(local_val_defs[sc])
            for is_abs, paths in uses_by_scope[sc]:
                for raw_path, alias in paths:
                    path = raw_path[:-1] if raw_path[-1:] == ["self"] else raw_path
                    if not path:
                        continue
                    if path[-1] == "*":
                        mod_path = path[:-1]
                        if mod_path == ["super"] and not is_abs:
                            super_globs.append(mod_path)
                        elif mod_path in (["std", "panic"], ["core", "panic"]):
                            panic_globs.append((is_abs, mod_path))
                        else:
                            alien_globs.append((is_abs, mod_path))
                    else:
                        bound = alias or path[-1]
                        if (
                            not is_abs
                            and len(path) == 1
                            and path[0] not in ("self", "super", "std", "core")
                            and bound not in ("std", "core", "catch_unwind", "AssertUnwindSafe")
                        ):
                            deferred_mod_aliases.append((path[0], bound))
                            exempt = True
                        elif (
                            not is_abs
                            and len(path) == 2
                            and path[0] not in ("self", "super")
                            and path[1] in ("catch_unwind", "AssertUnwindSafe")
                            and bound == path[1]
                        ):
                            deferred_alias_uses.append((path[0], path[1]))
                            exempt = True
                        else:
                            explicit_uses.append((is_abs, path, alias))
                            if not is_abs and path[0] in ("self", "super"):
                                exempt = trusted_self_super_kind(sc, info, path, bound) is not None
                            elif path in (["std"], ["core"]) and bound == path[0]:
                                exempt = not _is_extern_blocked(scopes, extern_blocked, sc, bound)
                            elif path in (["std", "panic"], ["core", "panic"]):
                                exempt = bound not in ("std", "core", "catch_unwind", "AssertUnwindSafe")
                            elif path == ["std", "panic", "catch_unwind"]:
                                exempt = bound == "catch_unwind"
                            elif path in (["std", "panic", "AssertUnwindSafe"], ["core", "panic", "AssertUnwindSafe"]):
                                exempt = bound == "AssertUnwindSafe"
                            else:
                                exempt = False
                        if not exempt:
                            shadowed_type_here.add(bound)
                            shadowed_val_here.add(bound)
            st["type_blocked"].update(shadowed_type_here)
            st["val_blocked"].update(shadowed_val_here)
            for name in shadowed_type_here:
                st["std_panic_aliases"].discard(name)
                st["core_panic_aliases"].discard(name)
            if "catch_unwind" in shadowed_val_here:
                st["cu_trusted"] = False
            if "AssertUnwindSafe" in shadowed_val_here:
                st["aus_trusted"] = False

            def path_root_ok(is_abs, root_name):
                if is_abs:
                    return not _is_extern_blocked(scopes, extern_blocked, sc, root_name)
                return root_name not in st["type_blocked"] and not st["has_alien_glob"]

            super_envs = []
            super_type_blocked = set()
            super_val_blocked = set()
            for _ in super_globs:
                cur_mod = sc if info["is_mod"] else info["parent_mod"]
                pmod = scopes[cur_mod]["parent_mod"] if cur_mod is not None else None
                if pmod is not None:
                    pm = env[pmod]
                    super_envs.append(pm)
                    super_type_blocked.update(pm["type_blocked"])
                    super_val_blocked.update(pm["val_blocked"])

            def merge_mod_glob(src_env, *, propagate_alien):
                if propagate_alien:
                    st["has_alien_glob"] = True
                    st["std_panic_aliases"].clear()
                    st["core_panic_aliases"].clear()
                    st["cu_trusted"] = False
                    st["aus_trusted"] = False
                st["type_blocked"].update(src_env["type_blocked"])
                st["val_blocked"].update(src_env["val_blocked"])
                for name in src_env["type_blocked"]:
                    st["std_panic_aliases"].discard(name)
                    st["core_panic_aliases"].discard(name)
                if "catch_unwind" in src_env["val_blocked"]:
                    st["cu_trusted"] = False
                if "AssertUnwindSafe" in src_env["val_blocked"]:
                    st["aus_trusted"] = False
                if not propagate_alien:
                    blocked_types = shadowed_type_here | src_env["type_blocked"] | super_type_blocked
                    trusted_std = src_env["std_panic_aliases"] - blocked_types
                    trusted_core = src_env["core_panic_aliases"] - blocked_types
                    st["std_panic_aliases"].update(trusted_std)
                    st["core_panic_aliases"].update(trusted_core)
                    st["type_blocked"].difference_update(trusted_std | trusted_core)
                    if (
                        src_env["cu_trusted"]
                        and "catch_unwind" not in shadowed_val_here
                        and "catch_unwind" not in src_env["val_blocked"]
                        and "catch_unwind" not in super_val_blocked
                    ):
                        st["cu_trusted"] = True
                        st["val_blocked"].discard("catch_unwind")
                    if (
                        src_env["aus_trusted"]
                        and "AssertUnwindSafe" not in shadowed_val_here
                        and "AssertUnwindSafe" not in src_env["val_blocked"]
                        and "AssertUnwindSafe" not in super_val_blocked
                    ):
                        st["aus_trusted"] = True
                        st["val_blocked"].discard("AssertUnwindSafe")

            # Process `use super::*;` before alien globs, and alien globs before trusted
            # `std::panic::*` / `core::panic::*` globs, so evaluation is order-independent.
            for pm in super_envs:
                merge_mod_glob(pm, propagate_alien=pm["has_alien_glob"])

            if alien_globs:
                st["has_alien_glob"] = True
                st["std_panic_aliases"].clear()
                st["core_panic_aliases"].clear()
                st["cu_trusted"] = False
                st["aus_trusted"] = False

            if any(not path_root_ok(is_abs, mod_path[0]) for is_abs, mod_path in panic_globs):
                st["has_alien_glob"] = True
                st["std_panic_aliases"].clear()
                st["core_panic_aliases"].clear()
                st["cu_trusted"] = False
                st["aus_trusted"] = False
                shadowed_val_here.update(("catch_unwind", "AssertUnwindSafe"))
                st["val_blocked"].update(("catch_unwind", "AssertUnwindSafe"))

            for is_abs, mod_path in panic_globs:
                if path_root_ok(is_abs, mod_path[0]):
                    if (
                        mod_path[0] == "std"
                        and "catch_unwind" not in shadowed_val_here
                        and "catch_unwind" not in super_val_blocked
                    ):
                        st["cu_trusted"] = True
                        st["val_blocked"].discard("catch_unwind")
                    if "AssertUnwindSafe" not in shadowed_val_here and "AssertUnwindSafe" not in super_val_blocked:
                        st["aus_trusted"] = True
                        st["val_blocked"].discard("AssertUnwindSafe")

            for is_abs, path, alias in explicit_uses:
                bound = alias or path[-1]
                if not is_abs and path[0] in ("self", "super"):
                    kind = trusted_self_super_kind(sc, info, path, bound)
                    if kind == "cu" and bound not in shadowed_val_here:
                        st["cu_trusted"] = True
                        st["val_blocked"].discard("catch_unwind")
                        continue
                    if kind == "aus" and bound not in shadowed_val_here:
                        st["aus_trusted"] = True
                        st["val_blocked"].discard("AssertUnwindSafe")
                        continue
                    if kind == "std_panic" and bound not in shadowed_type_here:
                        st["std_panic_aliases"].add(bound)
                        st["core_panic_aliases"].discard(bound)
                        st["type_blocked"].discard(bound)
                        continue
                    if kind == "core_panic" and bound not in shadowed_type_here:
                        st["core_panic_aliases"].add(bound)
                        st["std_panic_aliases"].discard(bound)
                        st["type_blocked"].discard(bound)
                        continue
                    st["type_blocked"].add(bound)
                    st["val_blocked"].add(bound)
                    st["std_panic_aliases"].discard(bound)
                    st["core_panic_aliases"].discard(bound)
                    if bound == "catch_unwind":
                        st["cu_trusted"] = False
                    if bound == "AssertUnwindSafe":
                        st["aus_trusted"] = False
                    continue

                if path in (["std"], ["core"]) and bound == path[0]:
                    if path_root_ok(is_abs, bound) and bound not in shadowed_type_here:
                        st["type_blocked"].discard(bound)
                    else:
                        st["type_blocked"].add(bound)
                        st["std_panic_aliases"].discard(bound)
                        st["core_panic_aliases"].discard(bound)
                elif (
                    path == ["std", "panic"]
                    and bound not in ("std", "core", "catch_unwind", "AssertUnwindSafe")
                    and path_root_ok(is_abs, "std")
                    and bound not in shadowed_type_here
                ):
                    st["std_panic_aliases"].add(bound)
                    st["core_panic_aliases"].discard(bound)
                    st["type_blocked"].discard(bound)
                elif (
                    path == ["core", "panic"]
                    and bound not in ("std", "core", "catch_unwind", "AssertUnwindSafe")
                    and path_root_ok(is_abs, "core")
                    and bound not in shadowed_type_here
                ):
                    st["core_panic_aliases"].add(bound)
                    st["std_panic_aliases"].discard(bound)
                    st["type_blocked"].discard(bound)
                elif (
                    path == ["std", "panic", "catch_unwind"]
                    and bound == "catch_unwind"
                    and path_root_ok(is_abs, "std")
                    and bound not in shadowed_val_here
                ):
                    st["cu_trusted"] = True
                    st["val_blocked"].discard("catch_unwind")
                elif (
                    path in (["std", "panic", "AssertUnwindSafe"], ["core", "panic", "AssertUnwindSafe"])
                    and bound == "AssertUnwindSafe"
                    and path_root_ok(is_abs, path[0])
                    and bound not in shadowed_val_here
                ):
                    st["aus_trusted"] = True
                    st["val_blocked"].discard("AssertUnwindSafe")
                else:
                    st["type_blocked"].add(bound)
                    st["val_blocked"].add(bound)
                    st["std_panic_aliases"].discard(bound)
                    st["core_panic_aliases"].discard(bound)
                    if bound == "catch_unwind":
                        st["cu_trusted"] = False
                    if bound == "AssertUnwindSafe":
                        st["aus_trusted"] = False

            if deferred_mod_aliases:
                explicit_bounds = {a or p[-1] for _, p, a in explicit_uses}
                bound_counts = {}
                for _src, bnd in deferred_mod_aliases:
                    bound_counts[bnd] = bound_counts.get(bnd, 0) + 1
                rebound = {
                    bnd
                    for src, bnd in deferred_mod_aliases
                    if src != bnd or bound_counts[bnd] > 1 or bnd in explicit_bounds
                }
                st["std_panic_aliases"].difference_update(rebound)
                st["core_panic_aliases"].difference_update(rebound)
                for bnd in rebound:
                    if bound_counts.get(bnd, 0) > 1 or bnd in explicit_bounds:
                        shadowed_type_here.add(bnd)
                        shadowed_val_here.add(bnd)
                        st["type_blocked"].add(bnd)
                        st["val_blocked"].add(bnd)
                resolved_mod_bounds = set()
                for _ in range(len(deferred_mod_aliases)):
                    progressed = False
                    for src, bnd in deferred_mod_aliases:
                        if (
                            bnd in shadowed_type_here
                            or bnd in resolved_mod_bounds
                            or st["has_alien_glob"]
                            or src in st["type_blocked"]
                        ):
                            continue
                        if src in st["std_panic_aliases"]:
                            st["std_panic_aliases"].add(bnd)
                            st["core_panic_aliases"].discard(bnd)
                            st["type_blocked"].discard(bnd)
                            resolved_mod_bounds.add(bnd)
                            progressed = True
                        elif src in st["core_panic_aliases"]:
                            st["core_panic_aliases"].add(bnd)
                            st["std_panic_aliases"].discard(bnd)
                            st["type_blocked"].discard(bnd)
                            resolved_mod_bounds.add(bnd)
                            progressed = True
                    if not progressed:
                        break
                for _src, bnd in deferred_mod_aliases:
                    if bnd not in resolved_mod_bounds:
                        shadowed_type_here.add(bnd)
                        shadowed_val_here.add(bnd)
                        st["type_blocked"].add(bnd)
                        st["val_blocked"].add(bnd)
                        st["std_panic_aliases"].discard(bnd)
                        st["core_panic_aliases"].discard(bnd)

            # Evaluate `use <alias>::{catch_unwind, AssertUnwindSafe};` order-independently
            # after all other same-scope `use` items have populated panic aliases.
            def alias_item_trusted(mod_name, item):
                if mod_name in st["type_blocked"] or st["has_alien_glob"]:
                    return False
                if item == "catch_unwind":
                    return mod_name in st["std_panic_aliases"]
                return mod_name in st["std_panic_aliases"] or mod_name in st["core_panic_aliases"]

            for mod_name, item in deferred_alias_uses:
                if not alias_item_trusted(mod_name, item):
                    shadowed_type_here.add(item)
                    shadowed_val_here.add(item)
                    st["type_blocked"].add(item)
                    st["val_blocked"].add(item)
                    if item == "catch_unwind":
                        st["cu_trusted"] = False
                    else:
                        st["aus_trusted"] = False
            for mod_name, item in deferred_alias_uses:
                if alias_item_trusted(mod_name, item) and item not in shadowed_val_here:
                    if item == "catch_unwind":
                        st["cu_trusted"] = True
                        st["val_blocked"].discard("catch_unwind")
                    else:
                        st["aus_trusted"] = True
                        st["val_blocked"].discard("AssertUnwindSafe")

            apply_local_defs(sc, st)
            env[sc] = st
            if snapshot(st) != old:
                changed = True
        if not changed:
            break

    return scopes, token_scope, env, extern_blocked, params_by_brace, raw_ident, offsets


def _valid_catch_unwind_call(tokens, at, fn_end, panic_env):
    scopes, token_scope, env, extern_blocked, params_by_brace, raw_ident, offsets = panic_env
    sc = token_scope[at]
    st = env[sc]
    if at > 0 and tokens[at - 1] == ".":
        return False
    if at > 0 and tokens[at - 1] == "::":
        if at >= 5 and tokens[at - 5 : at] == ["::", "std", "::", "panic", "::"]:
            return (at == 5 or _is_root_at(tokens, raw_ident, at - 6)) and not _is_extern_blocked(
                scopes, extern_blocked, sc, "std"
            )
        if at >= 4 and tokens[at - 4 : at] == ["std", "::", "panic", "::"]:
            if at >= 5 and not _is_root_at(tokens, raw_ident, at - 5):
                return False
            return "std" not in st["type_blocked"] and not st["has_alien_glob"]
        if at >= 2 and _is_kw_in(tokens, raw_ident, at - 2, ("self", "super")):
            target, via = _resolve_expr_mod_prefix(tokens, raw_ident, at, sc, scopes)
            if not via or target is None:
                return False
            tgt = env[target]
            return tgt["cu_trusted"] and "catch_unwind" not in tgt["val_blocked"]
        if at >= 2:
            mod = tokens[at - 2]
            target, _via = _resolve_expr_mod_prefix(tokens, raw_ident, at - 2, sc, scopes)
            if target is None:
                return False
            tgt = env[target]
            return mod not in tgt["type_blocked"] and mod in tgt["std_panic_aliases"]
        return False
    if "catch_unwind" in st["val_blocked"] or (st["has_alien_glob"] and not st["cu_trusted"]):
        return False
    return not _is_value_shadowed_at(
        tokens, at, "catch_unwind", token_scope, scopes, params_by_brace, fn_end, raw_ident, offsets
    )


def _unwrap_assert_unwind_safe(tokens, lo, hi, fn_end, panic_env):
    if lo >= hi:
        return None
    scopes, token_scope, env, extern_blocked, params_by_brace, raw_ident, offsets = panic_env
    sc = token_scope[lo]
    st = env[sc]
    prefixes = (
        (["::", "std", "::", "panic", "::"], "abs_std"),
        (["::", "core", "::", "panic", "::"], "abs_core"),
        (["std", "::", "panic", "::"], "std"),
        (["core", "::", "panic", "::"], "core"),
        ([], "bare"),
    )
    for prefix, kind in prefixes:
        step = len(prefix)
        if tokens[lo : lo + step] != prefix:
            continue
        if tokens[lo + step : lo + step + 2] != ["AssertUnwindSafe", "("]:
            continue
        if matching(tokens, lo + step + 1) != hi - 1:
            return None
        if kind == "abs_std" and _is_extern_blocked(scopes, extern_blocked, sc, "std"):
            return None
        if kind == "abs_core" and _is_extern_blocked(scopes, extern_blocked, sc, "core"):
            return None
        if kind == "std" and ("std" in st["type_blocked"] or st["has_alien_glob"]):
            return None
        if kind == "core" and ("core" in st["type_blocked"] or st["has_alien_glob"]):
            return None
        if kind == "bare" and (
            "AssertUnwindSafe" in st["val_blocked"]
            or (st["has_alien_glob"] and not st["aus_trusted"])
            or _is_value_shadowed_at(
                tokens, lo, "AssertUnwindSafe", token_scope, scopes, params_by_brace, fn_end, raw_ident, offsets
            )
        ):
            return None
        return lo + step
    p = lo
    while p + 1 < hi and tokens[p + 1] == "::" and _is_kw_in(tokens, raw_ident, p, ("self", "super")):
        p += 2
    if p + 3 < hi and tokens[p + 1 : p + 4] == ["::", "AssertUnwindSafe", "("] and matching(tokens, p + 3) == hi - 1:
        mod = tokens[p]
        target, _via = _resolve_expr_mod_prefix(tokens, raw_ident, p, sc, scopes)
        if target is not None:
            tgt = env[target]
            if mod not in tgt["type_blocked"] and mod in (tgt["std_panic_aliases"] | tgt["core_panic_aliases"]):
                return p + 2
    return None


def catch_unwind_arguments(tokens, masked, start, end, panic_env=None):
    """Only the closure body runs under the guard. Argument construction is eager."""
    if panic_env is None:
        panic_env = _panic_scope_env(tokens, masked)
    spans = []
    for at in positions(tokens, "catch_unwind", masked):
        if not start <= at < end or not called(tokens, at):
            continue
        if not _valid_catch_unwind_call(tokens, at, end, panic_env):
            continue
        paren = angle_end(tokens, at + 2) if tokens[at + 1 : at + 2] == ["::"] else at + 1
        lo, hi = paren + 1, matching(tokens, paren)
        if hi >= end:
            continue
        if tokens[hi - 1] == ",":
            hi -= 1
        aus_at = _unwrap_assert_unwind_safe(tokens, lo, hi, end, panic_env)
        if aus_at is not None:
            lo, hi = aus_at + 2, hi - 1
            if tokens[hi - 1] == ",":
                hi -= 1
            if tokens[lo:hi] == ["job"]:
                spans.append((lo, hi))
                continue
        if tokens[lo : lo + 1] == ["move"]:
            lo += 1
        if tokens[lo : lo + 2] == ["|", "|"]:
            spans.append((lo + 2, hi))
    return spans


def runs_inside(tokens, sequence, spans):
    """The cancellation workers can hand the job itself to AssertUnwindSafe."""
    return any(
        occurrences(tokens, sequence, lo, hi) or (sequence == ["job", "("] and tokens[lo:hi] == ["job"])
        for lo, hi in spans
    )


def node_run_body(tokens, start, end):
    """Find the one closure actually submitted to both Node worker routes."""
    bindings = occurrences(tokens, ["let", "run", "="], start, end)
    if len(bindings) != 1:
        return None
    lo = bindings[0] + 3
    if tokens[lo] == "move":
        lo += 1
    if tokens[lo : lo + 2] != ["|", "|"]:
        return None
    lo += 2
    return closure_body(tokens, end, lo)


def panic_boundary_violations(root, include_sdk=True):
    """`(path, line, reason)`: each entry call that does not run inside `catch_unwind`, judged
    in its entry function's body alone. A missing file or function fails closed at line 1."""
    found = []
    parsed_cache = {}
    for relative, function, guarded, wired, node_only in PANIC_BOUNDARIES:
        if node_only and not include_sdk:
            continue
        path = root / relative
        missing = (relative, 1, PANIC_MISSING.format(function=function))
        if not path.is_file():
            found.append(missing)
            continue
        cached = parsed_cache.get(relative)
        if cached is None:
            source = path.read_text()
            tokens, offsets = rust_tokens(source, literals=True)
            raw_ident = [tok != "0" and source[off : off + 2] == "r#" for tok, off in zip(tokens, offsets)]
            masked = bytearray(len(tokens))
            for start, end in test_only(tokens):
                masked[start:end] = b"\1" * (end - start)
            panic_env = _panic_scope_env(tokens, masked, raw_ident=raw_ident, offsets=offsets)
            cached = (source, tokens, offsets, masked, panic_env)
            parsed_cache[relative] = cached
        source, tokens, offsets, masked, panic_env = cached
        bodies = function_bodies(tokens, function, masked)
        if not bodies:
            found.append(missing)
        for definition, start, end in bodies:
            spans = catch_unwind_arguments(tokens, masked, start, end, panic_env=panic_env)
            if node_only and function == "start":
                body = node_run_body(tokens, start, end)
                spans = [(lo, hi) for lo, hi in spans if body and body[0] <= lo and hi <= body[1]]
            for call in guarded:
                sequence = call_tokens(call)
                places = occurrences(tokens, sequence, start, end)
                escaping = [at for at in places if not any(lo <= at < hi for lo, hi in spans)]
                if escaping:
                    found.extend(
                        (
                            relative,
                            source.count("\n", 0, offsets[at]) + 1,
                            PANIC_ESCAPES.format(call=call, function=function),
                        )
                        for at in escaping
                    )
                elif not runs_inside(tokens, sequence, spans):
                    found.append(
                        (
                            relative,
                            source.count("\n", 0, offsets[definition]) + 1,
                            PANIC_UNGUARDED.format(call=call, function=function),
                        )
                    )
            for call in wired:
                sites = occurrences(tokens, call_tokens(call), start, end)
                if node_only and function == "start":
                    sites = [at for at in sites if body and at >= body[1]]
                if not sites:
                    found.append(
                        (
                            relative,
                            source.count("\n", 0, offsets[definition]) + 1,
                            PANIC_UNWIRED.format(call=call, function=function),
                        )
                    )
    return found


def worker_fault_violations(source):
    """Compatibility wrapper: enforces all declared test-only fault features."""
    return fault_feature_violations(source)


def violations(path, source):
    """Return line/reason pairs; intentionally reject marker text in comments too."""
    found = []
    lines = source.splitlines()
    entry = path.name in ("lib.rs", "mod.rs")
    limit = 200 if entry else 999
    if len(lines) > limit:
        kind = "entry file" if entry else "production file"
        found.append((limit + 1, f"{kind} has {len(lines)} physical lines; maximum is {limit}"))
    found.extend(overlay_terminology_violations(path, source))
    if path.suffix != ".rs":
        return found
    for match in ATTR.finditer(source):
        body = match[1].strip()
        if TEST_ATTR.match(body) or (re.match(r"cfg(?:_attr)?\b", body) and TEST_CFG.search(body)):
            if re.match(r"cfg\b", body) and fault_feature_cfg(path, body):
                continue
            found.append((source.count("\n", 0, match.start()) + 1, "test-only attribute in product source"))
    for match in CFG_MACRO.finditer(source):
        if TEST_CFG.search(match[1]):
            found.append((source.count("\n", 0, match.start()) + 1, "test-only cfg! in product source"))
    if DOC_CODE.search(source):
        found.append((1, "put fenced executable documentation examples outside src/"))
    found.extend((line, BARE_SPAWN) for line in bare_thread_spawns(source))
    if entry:
        for number, line in enumerate(lines, 1):
            code = line.split("//", 1)[0].strip()
            if IMPL.search(code):
                found.append((number, "implementation construct in declaration/delegation entry file"))
    if crate_name(path) == "layerfs-storage" and any(part in ("encoding", "pack") for part in path.parts):
        for match in re.finditer(r"\b(?:rusqlite|sqlite)\s*::", source):
            found.append(
                (source.count("\n", 0, match.start()) + 1, "engine access under encoding/ or pack/; use source seam")
            )
    found.extend(shared_part_violations(path, source))
    found.extend(unsafe_violations(path, source))
    found.extend(component_violations(path, source))
    return found


def overlay_terminology_violations(path, source):
    """Guard the renamed SQL/API concepts; generic temporary buffers remain valid."""
    if crate_name(path) not in {"layerfs-overlay", "layerfs-vfs", "layerfs-daemon"}:
        return []
    retired = (
        r"\b(?:Dentry|Dentries|DENTRY\w*|dentry\w*|ScratchRecord|SCRATCH_BYTES|"
        r"OverlayScratch|IndexedScratch\w*|indexed_scratch\w*|owned_scratch\w*|"
        r"scratch_(?:rows|bytes|page|contains|get|apply|keys\w*)|put_scratch|"
        r"IndexedScope|IndexedKey|IndexedChange|IndexedApply|ExpectedValue)\b|"
        r"\b(?:StatementKind|ServiceClass)::Scratch\b|"
        r"\b(?:TABLE|FROM|INTO|UPDATE|ON)\s+scratch\b|"
        r"\bpub\s+(?:struct|enum|trait)\s+Scratch\w*\b"
    )
    found = [
        (
            source.count("\n", 0, match.start()) + 1,
            "retired overlay concept name; use directory_entry or operation_record terminology",
        )
        for match in re.finditer(retired, source)
    ]
    if "scratch" in path.name or "dentry" in path.name:
        found.append((1, "retired overlay concept filename"))
    return found


def retired_name_violations(path, source):
    """A retired name anywhere in a tracked file outside frozen history."""
    if path.as_posix().startswith(FROZEN_HISTORY):
        return []
    return [
        (number, RETIRED_NAME)
        for number, line in enumerate(source.splitlines(), 1)
        if any(name in line for name in RETIRED_NAMES)
    ]


def tracked_files(root):
    listed = subprocess.run(
        ["git", "-C", str(root), "ls-files", "-z"], check=True, capture_output=True, timeout=60
    ).stdout
    return [Path(name) for name in listed.decode().split("\0") if name]


def retired_name_findings(root):
    """`(count, [(path, line, reason)])`: every retired name in the tracked text files under `root`."""
    files, found = tracked_files(root), []
    for relative in files:
        path = root / relative
        if not path.is_file():
            continue
        try:
            source = path.read_text()
        except UnicodeDecodeError:
            continue
        found += [(relative, line, reason) for line, reason in retired_name_violations(relative, source)]
    return len(files), found


def retired_names_main(root):
    """`--retired-names`: only the retired-name scan, so a reappearance is the whole verdict."""
    scanned, found = retired_name_findings(root)
    for relative, line, reason in found:
        print(f"{relative}:{line}: {reason}")
    if found:
        print(f"FAIL: {len(found)} line(s) name a retired name")
        return 1
    print(f"PASS: no retired names in {scanned} tracked files (frozen history excepted)")
    return 0


def ai_attribution_violations(author, message):
    """`[(line, reason)]` for one commit: an AI or bot author (line 0) or `Co-authored-by:` line."""
    found = [(0, f"{AI_AUTHOR}: {author}")] if author and AI_IDENTITY.search(author) else []
    for number, line in enumerate(message.splitlines(), 1):
        match = CO_AUTHOR.match(line)
        if match and AI_IDENTITY.search(match.group(1)):
            found.append((number, f"{AI_CO_AUTHOR}: {match.group(1).strip()}"))
    return found


def commits_in(root, revisions):
    """`[(sha, author, message)]` for each commit `git log <revisions>` lists."""
    listed = subprocess.run(
        ["git", "-C", str(root), "log", "-z", "--format=%H%x1f%an <%ae>%x1f%B", revisions],
        check=True,
        capture_output=True,
        timeout=60,
    ).stdout.decode()
    return [tuple(entry.split("\x1f", 2)) for entry in listed.split("\0") if entry.strip()]


def ai_co_authors_main(root, target):
    """`--ai-co-authors [RANGE|FILE]`: refuse AI credit in a range's commits or in one message file."""
    if Path(target).is_file():
        checked = [(target, "", Path(target).read_text())]
    else:
        checked = commits_in(root, target)
    found = [
        (name, line, reason)
        for name, author, message in checked
        for line, reason in ai_attribution_violations(author, message)
    ]
    for name, line, reason in found:
        print(f"{name[:10] if len(name) == 40 else name}:{line}: {reason}")
    if found:
        print(f"FAIL: {len(found)} AI attribution(s) in {target}")
        return 1
    print(f"PASS: no AI author or co-author in {len(checked)} commit message(s) ({target})")
    return 0


def production_files(root, include_sdk=True):
    """Known product inputs; tests/examples/tools are deliberately outside this scope."""
    files = set()
    for package in crate_directories(root):
        if not include_sdk and package == root / "api/crates/layerfs-node":
            continue
        if not package.is_dir():
            continue
        files.update(path for path in (package / "src").rglob("*") if path.is_file() and path.suffix in (".rs", ".sql"))
        files.update(path for path in (package / "sql").rglob("*.sql") if path.is_file())
    if not include_sdk:
        return sorted(files)
    files.update(api_javascript_files(root / "api"))
    return sorted(files)


def source_findings(root, files):
    """Each product file's findings, judged on its path from the repository root down:
    a checkout under a folder named `src` or `crates` must not move a crate's `src`."""
    found = []
    for path in files:
        relative = path.relative_to(root)
        found.extend((relative, line, reason) for line, reason in violations(relative, path.read_text()))
    return found


def main():
    # --skip-sdk leaves the Node binding and api/'s JS packages out of the scan; CI uses it (owner, 2026-10-23).
    # --retired-names runs only the retired-name scan.
    # --ai-co-authors [RANGE|FILE] checks commit messages only (default origin/main..HEAD).
    root = Path(__file__).resolve().parents[1]
    if "--retired-names" in sys.argv[1:]:
        return retired_names_main(root)
    if "--ai-co-authors" in sys.argv[1:]:
        rest = sys.argv[sys.argv.index("--ai-co-authors") + 1 :]
        return ai_co_authors_main(root, rest[0] if rest else "origin/main..HEAD")
    files = production_files(root, include_sdk="--skip-sdk" not in sys.argv[1:])
    failures = 0
    for relative, line, reason in source_findings(root, files):
        print(f"{relative}:{line}: {reason}")
        failures += 1
    for relative, line, reason in panic_boundary_violations(root, include_sdk="--skip-sdk" not in sys.argv[1:]):
        print(f"{relative}:{line}: {reason}")
        failures += 1
    for name in RETIRED_PACKAGES:
        if any((root / relative / name).exists() for relative in CRATE_ROOTS):
            print(f"crates/{name}: {RETIRED_PACKAGE}")
            failures += 1
    manifests = {root / "Cargo.toml" for root in crate_directories(root) if (root / "Cargo.toml").is_file()}
    packages = {manifest.parent: tomllib.loads(manifest.read_text())["package"]["name"] for manifest in manifests}
    for manifest in sorted(manifests):
        manifest_text = manifest.read_text()
        for line, reason in dependency_violations(manifest_text) + fault_feature_violations(manifest_text):
            print(f"{manifest.relative_to(root)}:{line}: {reason}")
            failures += 1
    root_manifest = root / "Cargo.toml"
    if root_manifest.is_file():
        for line, reason in fault_feature_violations(root_manifest.read_text()):
            print(f"{root_manifest.relative_to(root)}:{line}: {reason}")
            failures += 1
    parsed = {
        str(path.relative_to(root)): tomllib.loads(path.read_text()) for path in manifests | {root / "Cargo.toml"}
    }
    config = root / ".cargo/config.toml"
    config = tomllib.loads(config.read_text()) if config.is_file() else {}
    for name, reason in fuser_source_violations(parsed, tomllib.loads((root / "Cargo.lock").read_text()), config):
        print(f"{name}:1: {reason}")
        failures += 1
    for package in packages:
        for path in sorted((package / "tests").rglob("*.rs")):
            for line, reason in test_path_violations(path, path.read_text(), packages):
                print(f"{path.relative_to(root)}:{line}: {reason}")
                failures += 1
    for relative, line, reason in retired_name_findings(root)[1]:
        print(f"{relative}:{line}: {reason}")
        failures += 1
    if failures:
        print(f"FAIL: {failures} product-source boundary violations")
        return 1
    print(f"PASS: scanned {len(files)} production Rust/SQL/JavaScript files; semantic review still required")
    if not files:
        print("No product source exists yet; this is only a policy setup check.")
    return 0


if __name__ == "__main__":
    sys.exit(main())

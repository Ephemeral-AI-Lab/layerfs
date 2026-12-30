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
# trial-fault from #433 and the Sandbox destruction gates). No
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
    "sandbox-fault": {
        "files": {"layerfs-sandbox": ("src/lifecycle/stage.rs",)},
        "forwards": {},
        "direct_cfg": True,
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
# (layerfs-project#352, owner approved 2026-12-14); the
# Sandbox installs the namespaces command filter (two prctl calls, D-8, after
# emptying the command's signal mask) and forks the helper and its command
# into their cgroups (one clone3, #113) in backend/namespaces/seccomp.rs.
# Their siblings stay unsafe-free. The comment in a lint name (`unsafe_code`) is not
# the bare word, so attr lines never trip the scan once comments are stripped.
UNSAFE_AUDITED_MODULE = {
    "layerfs-storage": ("src/encoding/codec.rs",),
    "layerfs-persistence": ("src/backend/sqlite/lifecycle/file_control.rs",),
    "layerfs-os": (
        "src/process/darwin.rs",
        "src/process/inherit.rs",
        "src/process/windows_stdio.rs",
        "src/process/exit_on.rs",
        "src/process/trim.rs",
        "src/windows_credential.rs",
        "src/windows_drive.rs",
        "src/windows_rename.rs",
        "src/windows_store/native.rs",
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
    "layerfs-service",
    "layerfs-api",
    "layerfs-cli",
    "layerfs-shell",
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
    "layerfs-service": "#![forbid(unsafe_code)]",
    "layerfs-api": "#![forbid(unsafe_code)]",
    "layerfs-cli": "#![forbid(unsafe_code)]",
    "layerfs-shell": "#![forbid(unsafe_code)]",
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
    "layerfs-shell": {"layerfs-os"},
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
        # Unix GC ownership plus native NTFS Store identity and writer admission.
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
    # Windows process entry only. Startup and all Workspace state stay in the daemon library.
    "layerfs-service": {"layerfs-daemon"},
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
    "layerfs-service": ENGINE,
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
    "layerfs-shell": API,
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


def test_path_findings(packages, sources):
    """Resolve the crate roots once per scan, and each include against its own source."""
    roots = {root.resolve(): name for root, name in packages.items()}
    for path, source in sources:
        includes = list(re.finditer(r'#\s*\[\s*path\s*=\s*"([^"]+)"\s*\]', source))
        if not includes:
            continue
        resolved = path.resolve()
        owner = next((root for root in roots if resolved.is_relative_to(root)), None)
        if owner is None or roots[owner] not in LAYER:
            continue
        for include in includes:
            target = (resolved.parent / include[1]).resolve()
            destination = next((root for root in roots if target.is_relative_to(root)), None)
            if destination is None:
                continue
            for _, reason in layer_violations(roots[owner], roots[destination], "test #[path]"):
                yield path, source.count("\n", 0, include.start()) + 1, reason


def test_path_violations(path, source, packages):
    """Check a single in-memory source against the same rules as a full scan."""
    return [(line, reason) for _, line, reason in test_path_findings(packages, [(path, source)])]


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
    "layerfs-service",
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
    sections = [(None, key, manifest.get(key, {})) for key in kinds]
    for selector, target in manifest.get("target", {}).items():
        sections.extend((selector, key, target.get(key, {})) for key in kinds)
    found = []
    for selector, kind, section in sections:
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
                        "an owning backend-neutral port; SQLite-backed Project "
                        "acquisition is allowed through that boundary"
                    )
                found.append((1, f"engine dependency in domain {name} -> {dependency}{guidance}"))
            # The CLI's own Windows child can leave a late redirector unmount.
            # Do not give Workspace a portable NFS or a build-time dependency.
            if (
                name == "layerfs-workspace"
                and selector == "cfg(windows)"
                and kind == "dependencies"
                and alias == dependency == "layerfs-nfs"
                and specification == {"path": "../../../engine/crates/layerfs-nfs"}
            ):
                continue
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
        if (
            name == "layerfs-workspace"
            and dependency == "layerfs-nfs"
            and path.match("control/crates/layerfs-workspace/src/route/windows/owner.rs")
            and re.compile(r"\s*LostUnc\s*::\s*(?:after_exit|on_retired_socket)\s*\(").match(source, match.end())
        ):
            continue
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
    # Module allowlists are repository-relative paths on every host.
    relative = Path(*path.parts[path.parts.index("src") :])
    code = "\n".join(line.split("//", 1)[0] for line in source.splitlines())
    if UNSAFE.search(code) and (crate in UNSAFE_FREE_CRATES or relative.as_posix() not in UNSAFE_AUDITED_MODULE[crate]):
        found.append((1, "unsafe outside the audited module boundary; see core/AGENTS.md"))
    if crate == "layerfs-os" and relative.as_posix() == "src/process/windows_stdio.rs":
        compact = "".join(code.split()).replace(",]", "]")
        declaration = (
            '#[link(name="kernel32")]unsafeextern"system"{'
            "fnSetHandleInformation(handle:RawHandle,mask:u32,flags:u32)->i32;}"
        )
        streams = ",".join(f"io::{name}().as_raw_handle()" for name in ("stdin", "stdout", "stderr"))
        clear = "unsafe{SetHandleInformation(handle,HANDLE_FLAG_INHERIT,0)}"
        if (
            declaration not in compact
            or "constHANDLE_FLAG_INHERIT:u32=1;" not in compact
            or f"forhandlein[{streams}]" not in compact
            or clear not in compact
            or compact.count("#[link(") != 1
            or compact.count("extern") != 1
            or compact.count("unsafe") != 3
            or compact.count("SetHandleInformation") != 2
        ):
            found.append((1, "only clearing inheritance on the three Windows CLI streams is allowed"))
    if crate == "layerfs-os" and relative.as_posix() == "src/windows_credential.rs":
        # Per-user DPAPI with both optional UI pointers absent. Only free its own output.
        compact = "".join(code.split()).replace(",)", ")")
        externs = re.findall(r'unsafeextern"system"\{([^{}]*)\}', compact)
        names = [name for block in externs for name in re.findall(r"fn(\w+)\(", block)]
        permitted = ["CryptProtectData", "CryptUnprotectData", "LocalFree"]
        args = "&mutentropy,ptr::null_mut(),ptr::null_mut(),CRYPTPROTECT_UI_FORBIDDEN,&mutoutput)"
        if (
            len(externs) != 2
            or names != permitted
            or any(len(re.findall(r"\b" + name + r"\s*\(", code)) != 2 for name in permitted)
            or compact.count("extern") != 2
            or compact.count("unsafe") != 7
            or compact.count("#[link(") != 2
            or '#[link(name="crypt32")]' not in compact
            or '#[link(name="kernel32")]' not in compact
            or "constCRYPTPROTECT_UI_FORBIDDEN:u32=1;" not in compact
            or "CryptProtectData(&mutinput,ptr::null()," + args not in compact
            or "CryptUnprotectData(&mutinput,ptr::null_mut()," + args not in compact
            or "unsafe{LocalFree(output.data.cast())}" not in compact
            or "unsafe{std::slice::from_raw_parts_mut(output.data,len)}" not in compact
            or "unsafe{ptr::write_volatile(byte,0)}" not in compact
        ):
            found.append((1, "Windows credentials permit only current-user DPAPI without UI and release of its output"))
    if crate == "layerfs-os" and relative.as_posix() == "src/windows_drive.rs":
        # Owner approval covers this declaration and its single read-only call.
        compact = "".join(code.split())
        declaration = 'unsafeextern"system"{fnQueryDosDeviceW(name:*constu16,target:*mutu16,capacity:u32)->u32;}'
        lookup = "unsafe{QueryDosDeviceW(name.as_ptr(),buf.as_mut_ptr(),buf.len()asu32)}"
        rest = compact.replace(declaration, "", 1).replace(lookup, "", 1)
        if (
            declaration not in compact
            or lookup not in compact
            or "unsafe" in rest.replace("unsafe_code", "")
            or "extern" in rest
        ):
            found.append((1, "Windows drive lookup permits only one QueryDosDeviceW declaration and call"))
    if crate == "layerfs-os" and relative.as_posix() == "src/windows_store/native.rs":
        # NTFS admission, fixed writer lock and the sole approved
        # disposition class on the terminal Workspace file handle.
        permitted = {
            "GetDriveTypeW",
            "GetVolumeInformationByHandleW",
            "GetFinalPathNameByHandleW",
            "GetFileInformationByHandle",
            "SetFileInformationByHandle",
            "GetKernelObjectSecurity",
            "GetTokenInformation",
            "LockFileEx",
            "UnlockFileEx",
        }
        compact = "".join(code.split())
        externs = re.findall(r'unsafeextern"system"\{([^{}]*)\}', compact)
        names = [name for block in externs for name in re.findall(r"fn(\w+)\(", block)]
        if (
            len(externs) != 2
            or len(names) != len(permitted)
            or set(names) != permitted
            or any(len(re.findall(r"\b" + name + r"\s*\(", code)) != 2 for name in permitted)
            or compact.count("extern") != 2
            or compact.count("unsafe") != 11
            or "fnSetFileInformationByHandle(file:Handle,class:i32,info:*constu8,size:u32)->i32;"
            not in compact.replace(",)", ")")
            or (
                "pub(super)fndispose(file:&File)->io::Result<()>{constFILE_DISPOSITION_INFO:i32=4;letdelete:u8=1;"
                "check(unsafe{SetFileInformationByHandle(file.as_raw_handle(),FILE_DISPOSITION_INFO,&delete,1)})}"
            )
            not in compact.replace(",)", ")")
            or compact.count("#[link(") != 2
            or '#[link(name="kernel32")]' not in compact
            or '#[link(name="advapi32")]' not in compact
            or "letcurrent=(-4isize)asHandle;" not in compact
            or "GetTokenInformation(current,1,buffer.as_mut_ptr().cast()," not in compact
            or "constOWNER_AND_DACL:u32=1|4;" not in compact
            or "GetKernelObjectSecurity(file.as_raw_handle(),OWNER_AND_DACL," not in compact
            or "low:0,high:1<<28," not in compact
            or "LockFileEx(raw,EXCLUSIVE|ifwait{0}else{FAIL_IMMEDIATELY},0,1,0,&mutpos" not in compact
            or "UnlockFileEx(raw,0,1,0,&mutpos" not in compact
        ):
            found.append(
                (1, "Windows NTFS permits reviewed identity checks, fixed lock and Workspace disposition only")
            )
    if crate == "layerfs-os" and relative.as_posix() == "src/windows_rename.rs":
        # One synchronous Windows file operation with an owned source handle.
        compact = "".join(code.split())
        approved = (
            "#![allow(unsafe_code)]",
            "constFILE_RENAME_INFORMATION:u32=10;",
            "letmutrequest=Rename{flags:0,root:0,bytes:(name.len()*2)asu32,name:[0;MAXIMUM_NAME_BYTES],};",
            (
                '#[link(name="ntdll")]unsafeextern"system"{fnNtSetInformationFile(file:*mutc_void,'
                "status:*mutIoStatus,info:*constRename,bytes:u32,class:u32,)->i32;}"
            ),
            "letbytes=offset_of!(Rename,name)asu32+self.request.bytes;",
            (
                "letrc=unsafe{NtSetInformationFile(self.file.as_raw_handle(),&mutstatus,"
                "&self.request,bytes,FILE_RENAME_INFORMATION,)};"
            ),
        )
        for fragment in approved:
            if compact.count(fragment) != 1:
                found.append((1, "Windows rename requires the reviewed non-replacing FileRenameInformation call"))
                break
            compact = compact.replace(fragment, "", 1)
        else:
            if any(word in compact for word in ("unsafe", "extern", "NtSetInformationFile", ".root=", ".flags=")):
                found.append((1, "Windows rename permits only one leaf rename on the owned file"))
    is_root = relative == Path("src/lib.rs") or (crate == "layerfs-service" and relative == Path("src/main.rs"))
    if is_root and UNSAFE_ROOT_ATTR[crate] not in source:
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
        # The Sandbox gate and its empty counterpart must be exact
        # complements. A platform alone must never select the gate.
        if spec.get("direct_cfg") and "".join(rest.split()) not in ("cfg()", "cfg(not())"):
            continue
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
    | (?P<char>(?:b?'(?:[^'\\]|\\.|\\u\{[0-9a-fA-F]{1,6}\})'))
    | (?P<lifetime>'[A-Za-z_]\w*)
    | (?P<number>\d[\w.]*)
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
BEFORE_CLOSURE = frozenset(("as", "break", "const", "do", "else", "for", "in", "move", "return", "static", "yield"))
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


def rust_tokens(source, *, paths=False):
    """`([token, …], [offset, …])` of Rust code with comments, strings, characters, lifetimes and
    numbers left out: identifiers (a raw one without `r#`) and punctuation, each at the offset
    where it starts."""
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
        elif kind == "comment":
            if text.startswith("/*") and "/*" in text[2:]:
                position = block_comment_end(source, match.start())
        elif kind in ("ident", "punct") or (paths and kind == "string" and text.startswith('"/')):
            tokens.append(text.removeprefix("r#"))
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


def scope_tree(tokens):
    """`(use_items, token_scope, scope_meta)`: parses every `use` once and builds the lexical
    brace-block hierarchy without confusing `use a::{b, c}` braces for blocks."""
    use_map = {}
    uses, index = [], 0
    while index < len(tokens):
        try:
            index = tokens.index("use", index)
        except ValueError:
            break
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
            is_mod = index >= 2 and tokens[index - 2] == "mod" and tokens[index - 1] not in PUNCTUATION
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
    """Index past the `>` that closes the `<` at `at`."""
    depth = 0
    for index in range(at, len(tokens)):
        if tokens[index] == "<":
            depth += 1
        elif tokens[index] == ">":
            depth -= 1
            if depth == 0:
                return index + 1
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
    a comma inside the type's `<…>` does not end it. `at` when there is no such type or block."""
    if tokens[at : at + 1] != ["->"]:
        return at
    depth = 0
    for index in range(at + 1, len(tokens)):
        if tokens[index] in "(<[":
            depth += 1
        elif tokens[index] in ")>]":
            depth -= 1
        elif tokens[index] == "{" and depth == 0:
            return index
        elif depth < 0:
            break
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
        prev = tokens[index - 1 : index]
        nxt = tokens[index + 1 : index + 2]
        if prev != ["::"] and nxt not in (["::"], ["!"], [":"], ["{"], ["("]):
            return True
    return False


def local_shadows(tokens, name, start, end, hide_nested_items=False):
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
            before = tokens[max(0, index - 1) : index]
            if not before or not (
                before[0] in CLOSING or (before[0] not in PUNCTUATION and before[0] not in BEFORE_CLOSURE)
            ):
                names, after = closure_parameters(tokens, index)
                if names and name in names:
                    shadows.append(closure_body(tokens, end, block_start(tokens, after)))
        index += 1
    return shadows, bindings


def scoped_spawns(tokens, masked, parameter, body):
    """Indexes of the `spawn`s that `parameter`, a `Scope`, starts in `body`; inner closures,
    nested items, or `let`/`for` bindings of the same name are left out."""
    start, end = body
    shadowed, _ = local_shadows(tokens, parameter, start, end, hide_nested_items=True)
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
        shadows, bindings = local_shadows(tokens, name, 0, len(tokens))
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
                            scope_shadows = local_shadows(tokens, name, 0, len(tokens))
                        shadows, bindings = scope_shadows
                        imported_scope = at not in bindings and not any(
                            inside <= at < beyond for inside, beyond in shadows
                        )
            if threaded or imported_scope:
                parameter, body = scope_closure(tokens, at)
                if parameter:
                    found.extend(offsets[index] for index in scoped_spawns(tokens, masked, parameter, body))
    return sorted({source.count("\n", 0, offset) + 1 for offset in found})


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
        path.relative_to(root).as_posix(): tomllib.loads(path.read_text()) for path in manifests | {root / "Cargo.toml"}
    }
    config = root / ".cargo/config.toml"
    config = tomllib.loads(config.read_text()) if config.is_file() else {}
    for name, reason in fuser_source_violations(parsed, tomllib.loads((root / "Cargo.lock").read_text()), config):
        print(f"{name}:1: {reason}")
        failures += 1
    tests = ((path, path.read_text()) for package in packages for path in sorted((package / "tests").rglob("*.rs")))
    for path, line, reason in test_path_findings(packages, tests):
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

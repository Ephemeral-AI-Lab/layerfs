import os
import subprocess
import tomllib
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

from check_product_boundary import (
    AI_AUTHOR,
    AI_CO_AUTHOR,
    BARE_SPAWN,
    FUSER_GIT,
    PANIC_BOUNDARIES,
    PANIC_ESCAPES,
    PANIC_MISSING,
    PANIC_UNGUARDED,
    PANIC_UNWIRED,
    RETIRED_NAME,
    RETIRED_NAMES,
    RETIRED_PACKAGES,
    ai_attribution_violations,
    commits_in,
    crate_directories,
    dependency_violations,
    fault_feature_violations,
    fuser_source_violations,
    layer_violations,
    panic_boundary_violations,
    production_files,
    retired_name_findings,
    retired_name_violations,
    source_findings,
    test_path_violations,
    unsafe_violations,
    violations,
    worker_fault_violations,
)


class ProductBoundaryTests(unittest.TestCase):
    def test_retired_names_stay_out_except_frozen_history(self):
        name = "LAYERFS_CONSTRUCTION" + "_WORKERS"
        source = f"ok\nexport {name}=1\n"
        for path in ("tools/run.py", "docs/lesson/x.md", "engine/crates/a/tests/b.rs", "AGENTS.md"):
            self.assertEqual(retired_name_violations(Path(path), source), [(2, RETIRED_NAME)])
        for path in ("docs/release-notes/0.1.6/README.md", "docs/releases/v0.1.6/CHANGELOG.md", "docs/research/a.md"):
            self.assertFalse(retired_name_violations(Path(path), source))
        self.assertFalse(retired_name_violations(Path("tools/run.py"), "LAYERFS_HOME=x\n"))

    def test_retired_name_scan_reads_tracked_files_only(self):
        name = RETIRED_NAMES[0]
        with TemporaryDirectory() as directory:
            root = Path(directory)
            git = ["git", "-C", directory, "-c", "user.name=t", "-c", "user.email=t@t"]
            subprocess.run([*git, "init", "-q"], check=True, timeout=60)
            (root / "tools").mkdir()
            (root / "tools/run.sh").write_text(f"export {name}=4\n")
            (root / "docs/research").mkdir(parents=True)
            (root / "docs/research/old.md").write_text(f"{name} was set\n")
            (root / "untracked.sh").write_text(f"export {name}=4\n")
            subprocess.run([*git, "add", "tools/run.sh", "docs/research/old.md"], check=True, timeout=60)
            scanned, found = retired_name_findings(root)
        self.assertEqual(scanned, 2)
        self.assertEqual(found, [(Path("tools/run.sh"), 1, RETIRED_NAME)])

    def test_commits_credit_no_ai_tool_or_bot(self):
        refused = [
            "Claude Opus 5.5 <noreply@anthropic.com>",
            "Claude Code <noreply@anthropic.com>",
            "Codex <codex@openai.com>",
            "Codex <noreply@openai.com>",
            "Devin <158243242+devin-ai-integration[bot]@users.noreply.github.com>",
            "Cursor Agent <cursoragent@cursor.com>",
            "Copilot <175728472+Copilot@users.noreply.github.com>",
            "gemini-code-assist[bot] <bot@users.noreply.github.com>",
        ]
        for value in refused:
            found = ai_attribution_violations("", f"Fix it\n\nCo-authored-by: {value}\n")
            self.assertEqual(found, [(3, f"{AI_CO_AUTHOR}: {value}")])
            self.assertEqual(
                ai_attribution_violations("", f"x\n\nco-authored-by:{value}"), [(3, f"{AI_CO_AUTHOR}: {value}")]
            )
        self.assertEqual(ai_attribution_violations(refused[4], "x"), [(0, f"{AI_AUTHOR}: {refused[4]}")])
        people = "Fix it\n\nCo-authored-by: Nanami <312767031+nanami-0713@users.noreply.github.com>\n"
        self.assertFalse(ai_attribution_violations("Claude Dupont <claude@example.org>", people))
        self.assertFalse(ai_attribution_violations("", "Mention noreply@anthropic.com outside a trailer\n"))

    def test_ai_attribution_scan_reads_the_given_range(self):
        with TemporaryDirectory() as directory:
            git = ["git", "-C", directory, "-c", "user.name=t", "-c", "user.email=t@t"]
            subprocess.run([*git, "init", "-q"], check=True, timeout=60)
            subprocess.run([*git, "commit", "-q", "--allow-empty", "-m", "base"], check=True, timeout=60)
            message = "work\n\nCo-authored-by: Codex <codex@openai.com>\n"
            subprocess.run([*git, "commit", "-q", "--allow-empty", "-m", message], check=True, timeout=60)
            commits = commits_in(Path(directory), "HEAD~1..HEAD")
        self.assertEqual(len(commits), 1)
        sha, author, body = commits[0]
        self.assertEqual((len(sha), author), (40, "t <t@t>"))
        self.assertEqual(ai_attribution_violations(author, body), [(3, f"{AI_CO_AUTHOR}: Codex <codex@openai.com>")])

    def test_native_fuse_owns_requests_without_reverse_daemon_dependency(self):
        path = Path("engine/crates/layerfs-vfs/src/ports.rs")
        for source in [
            "use layerfs_vfs::SourceView;",
            "use layerfs_overlay::NativeMount;",
            "use layerfs_content::filesystem::PathName;",
        ]:
            self.assertFalse(violations(path, source))
        for source in [
            "use layerfs_daemon::Pending;",
            "use layerfs_persistence::SqliteHandles;",
            "use layerfs_api::WorkspaceApi;",
        ]:
            self.assertTrue(violations(path, source))
        self.assertTrue(unsafe_violations(path, "unsafe fn syscall() {}"))
        root = Path("engine/crates/layerfs-vfs/src/lib.rs")
        self.assertFalse(unsafe_violations(root, "#![forbid(unsafe_code)]"))
        self.assertTrue(unsafe_violations(root, "mod mount;"))
        prefix = '[package]\nname="layerfs-fuse"\n[dependencies]\n'
        self.assertTrue(dependency_violations(prefix + 'layerfs-daemon={path="../layerfs-daemon"}'))
        self.assertFalse(
            dependency_violations(
                '[package]\nname="layerfs-daemon"\n[dependencies]\nlayerfs-fuse={path="../layerfs-fuse"}'
            )
        )

    def test_worker_fault_feature_stays_in_the_worker_server_and_off(self):
        # #828: the guest worker's server is layerfs-api `worker/`, the host
        # worker's is layerfs-store `admin/host_worker/`.
        guest = Path("api/crates/layerfs-api/src/worker")
        host = Path("control/crates/layerfs-store/src/admin/host_worker")
        switch = '#[cfg(feature = "worker-fault")]\npub mod fault;'
        for path in (guest / "mod.rs", guest / "connection.rs", guest / "fault.rs", host / "write_queue.rs"):
            self.assertFalse(violations(path, switch), path)
            self.assertFalse(violations(path, '#[cfg(not(feature = "worker-fault"))]\nmod plain;'))
        # no other file of those crates, and no other crate, may name it
        for path in (
            Path("api/crates/layerfs-api/src/families/store/mod.rs"),
            Path("control/crates/layerfs-store/src/admin/with_users.rs"),
            Path("control/crates/layerfs-inspect/src/doctor/runner.rs"),
            Path("control/crates/layerfs-sandbox/src/worker/fault.rs"),
        ):
            self.assertTrue(violations(path, switch), path)
        # it excuses no other test-only predicate, feature or attribute
        server = guest / "serve.rs"
        for source in (
            '#[cfg(any(test, feature = "worker-fault"))]\nmod fault;',
            '#[cfg(feature = "worker-faults")]\nmod fault;',
            '#[cfg(all(feature = "worker-fault", feature = "mock"))]\nmod fault;',
            '#[cfg_attr(feature = "worker-fault", test)]\nfn check() {}',
            "#[cfg(test)]\nmod tests;",
            "#[test]\nfn check() {}",
        ):
            self.assertTrue(violations(server, source), source)
        self.assertTrue(violations(server, 'fn f() -> bool { cfg!(feature = "worker-fault") }'))

        owner = '[package]\nname="layerfs-store"\n[features]\nworker-fault=[]\n'
        self.assertFalse(worker_fault_violations(owner))
        self.assertTrue(worker_fault_violations(owner + 'default=["worker-fault"]\n'))
        self.assertTrue(worker_fault_violations(owner + 'machine=["worker-fault"]\n'))
        # layerfs-api's own feature forwards the host worker's, and only that
        api = '[package]\nname="layerfs-api"\n[features]\n'
        self.assertFalse(worker_fault_violations(api + 'worker-fault=["layerfs-store/worker-fault"]\n'))
        self.assertTrue(worker_fault_violations(api + 'worker-fault=["layerfs-sandbox/worker-fault"]\n'))
        self.assertTrue(worker_fault_violations(api + 'default=["worker-fault"]\n'))
        self.assertTrue(worker_fault_violations(api + 'fault=["layerfs-store/worker-fault"]\n'))
        user = '[package]\nname="layerfs-cli"\n'
        edge = 'layerfs-api={path="../a",features=["worker-fault"]}\n'
        self.assertFalse(worker_fault_violations(user + '[dependencies]\nlayerfs-api={path="../a"}\n'))
        for table in ("dependencies", "dev-dependencies", "target.'cfg(unix)'.dependencies"):
            self.assertTrue(worker_fault_violations(f"{user}[{table}]\n{edge}"), table)
        self.assertTrue(worker_fault_violations(user + '[features]\nfault=["layerfs-api/worker-fault"]\n'))
        self.assertTrue(worker_fault_violations(user + "[features]\nworker-fault=[]\n"))

    def test_daemon_and_store_fault_features_stay_owned_and_off(self):
        # #214: daemon-fault belongs to layerfs-daemon workspace paths and
        # layerfs-store-service reclaim; store-fault belongs to
        # layerfs-persistence upgrade/session and layerfs-store admin/backup.
        daemon_switch = '#[cfg(feature = "daemon-fault")]\npub mod fault;'
        for path in (
            Path("engine/crates/layerfs-daemon/src/workspace/mod.rs"),
            Path("engine/crates/layerfs-daemon/src/workspace/fault.rs"),
            Path("engine/crates/layerfs-daemon/src/workspace/route/dispatch.rs"),
            Path("engine/crates/layerfs-store-service/src/workspace/owner/reclaim/drainer.rs"),
        ):
            self.assertFalse(violations(path, daemon_switch), path)
            self.assertFalse(violations(path, '#[cfg(not(feature = "daemon-fault"))]\nmod plain;'), path)
        for path in (
            Path("engine/crates/layerfs-daemon/src/application/connection/workers.rs"),
            Path("engine/crates/layerfs-daemon/src/workspace/status/doctor.rs"),
            Path("engine/crates/layerfs-store-service/src/families/store/mod.rs"),
            Path("control/crates/layerfs-store/src/admin/fault.rs"),
        ):
            self.assertTrue(violations(path, daemon_switch), path)
        self.assertTrue(
            violations(
                Path("engine/crates/layerfs-daemon/src/workspace/fault.rs"),
                'fn f() -> bool { cfg!(feature = "daemon-fault") }',
            )
        )
        self.assertTrue(
            violations(
                Path("engine/crates/layerfs-daemon/src/workspace/fault.rs"),
                '#[cfg(all(feature = "daemon-fault", feature = "store-fault"))]\nmod mixed;',
            )
        )

        store_switch = '#[cfg(feature = "store-fault")]\npub mod fault;'
        for path in (
            Path("engine/crates/layerfs-persistence/src/backend/mod.rs"),
            Path("engine/crates/layerfs-persistence/src/backend/fault.rs"),
            Path("engine/crates/layerfs-persistence/src/backend/sqlite/upgrade/run.rs"),
            Path("engine/crates/layerfs-persistence/src/backend/sqlite/session/checkpointer.rs"),
            Path("engine/crates/layerfs-persistence/src/backend/postgresql/upgrade/run.rs"),
            Path("engine/crates/layerfs-persistence/src/internals.rs"),
            Path("control/crates/layerfs-store/src/admin/mod.rs"),
            Path("control/crates/layerfs-store/src/admin/fault.rs"),
            Path("control/crates/layerfs-store/src/admin/maintenance/upgrade.rs"),
            Path("control/crates/layerfs-store/src/admin/open/close.rs"),
            Path("control/crates/layerfs-store/src/backup/jobs/progress.rs"),
        ):
            self.assertFalse(violations(path, store_switch), path)
        for path in (
            Path("engine/crates/layerfs-persistence/src/lib.rs"),
            Path("engine/crates/layerfs-persistence/src/gc/compact.rs"),
            Path("control/crates/layerfs-store/src/data/project/mod.rs"),
            Path("api/crates/layerfs-api/src/worker/fault.rs"),
        ):
            self.assertTrue(violations(path, store_switch), path)

        reclaim = '[package]\nname="layerfs-store-service"\n[features]\n'
        self.assertFalse(fault_feature_violations(reclaim + "daemon-fault=[]\n"))
        self.assertTrue(fault_feature_violations(reclaim + 'default=["daemon-fault"]\n'))
        self.assertTrue(fault_feature_violations(reclaim + 'other=["daemon-fault"]\n'))

        daemon = '[package]\nname="layerfs-daemon"\n[features]\n'
        self.assertFalse(fault_feature_violations(daemon + 'daemon-fault=["layerfs-store-service/daemon-fault"]\n'))
        self.assertTrue(fault_feature_violations(daemon + 'daemon-fault=["layerfs-persistence/store-fault"]\n'))
        self.assertTrue(fault_feature_violations(daemon + 'default=["daemon-fault"]\n'))

        persistence = '[package]\nname="layerfs-persistence"\n[features]\n'
        self.assertFalse(fault_feature_violations(persistence + "store-fault=[]\n"))
        self.assertTrue(fault_feature_violations(persistence + 'default=["store-fault"]\n'))

        store = '[package]\nname="layerfs-store"\n[features]\n'
        self.assertFalse(fault_feature_violations(store + 'store-fault=["layerfs-persistence/store-fault"]\n'))
        self.assertTrue(fault_feature_violations(store + 'machine=["store-fault"]\n'))
        self.assertTrue(fault_feature_violations(store + 'default=["layerfs-persistence/store-fault"]\n'))

        stage = Path("control/crates/layerfs-store/src/admin/stage.rs")
        self.assertFalse(violations(stage, store_switch))
        self.assertFalse(violations(stage, '#[cfg(not(feature = "store-fault"))]\nmacro_rules! stage { () => {}; }'))
        cli = '[package]\nname="layerfs-cli"\n[features]\n'
        self.assertFalse(fault_feature_violations(cli + 'store-fault=["layerfs-store/store-fault"]\n'))
        self.assertTrue(fault_feature_violations(cli + 'store-fault=["layerfs-persistence/store-fault"]\n'))
        self.assertTrue(fault_feature_violations(cli + 'default=["store-fault"]\n'))
        self.assertTrue(violations(Path("api/crates/layerfs-cli/src/main.rs"), store_switch))

        api = '[package]\nname="layerfs-api"\n'
        self.assertTrue(fault_feature_violations(api + "[features]\nstore-fault=[]\n"))
        self.assertTrue(fault_feature_violations(api + "[features]\ndaemon-fault=[]\n"))
        self.assertTrue(
            fault_feature_violations(api + '[dependencies]\nlayerfs-store={path="../s",features=["store-fault"]}\n')
        )
        self.assertTrue(
            fault_feature_violations(
                api + '[dev-dependencies]\nlayerfs-daemon={path="../d",features=["daemon-fault"]}\n'
            )
        )
        self.assertTrue(
            fault_feature_violations(
                '[workspace]\n[workspace.dependencies]\nlayerfs-daemon={path="d",features=["daemon-fault"]}\n'
            )
        )
        self.assertTrue(
            fault_feature_violations(
                '[workspace]\n[workspace.dependencies]\nlayerfs-store={path="s",features=["store-fault"]}\n'
            )
        )

    def test_overlay_terminology_distinguishes_records_from_temporary_buffers(self):
        path = Path("engine/crates/layerfs-overlay/src/contract/types.rs")
        for source in [
            "pub struct Dentry {}",
            "pub struct ScratchRecord {}",
            "pub struct IndexedScope {}",
            "fn f() { StatementKind::Scratch; }",
        ]:
            self.assertTrue(violations(path, source))
        self.assertFalse(violations(path, "pub struct DirectoryEntry {}\npub struct OperationRecord {}"))
        self.assertFalse(violations(path, "fn encode() { let scratch = Vec::new(); } // temporary buffer"))
        sql = Path("engine/crates/layerfs-overlay/sql/schema.sql")
        self.assertTrue(violations(sql, "CREATE TABLE scratch (value BLOB);"))
        self.assertFalse(violations(sql, "CREATE TABLE operation_record (value BLOB);"))
        bridge = Path("engine/crates/layerfs-protocol/src/native/channel.rs")
        self.assertFalse(violations(bridge, "pub struct ScratchBuffer;"))

    def test_daemon_store_is_provider_independent(self):
        path = Path("engine/crates/layerfs-daemon/src/store/open.rs")
        for source in ["use layerfs_storage::Storage;", "use layerfs_history::HistoryCatalog;"]:
            self.assertFalse(violations(path, source))
        for source in [
            "use layerfs_persistence::SqliteHandles;",
            "use layerfs_sdk::RemoteObjects;",
            "use rusqlite::Connection;",
            "use std::path::{Path, PathBuf};",
        ]:
            self.assertTrue(violations(path, source))
        bootstrap = Path("engine/crates/layerfs-daemon/src/bootstrap.rs")
        self.assertFalse(violations(bootstrap, "use layerfs_persistence::SqliteHandles;"))

    def test_persistence_seal_ffi_is_limited_to_the_authorized_module(self):
        base = Path("engine/crates/layerfs-persistence/src")
        ffi = "fn seal() { unsafe { file_control(); } }"
        self.assertFalse(unsafe_violations(base / "backend/sqlite/lifecycle/file_control.rs", ffi))
        for sibling in ["backend/sqlite/lifecycle/seal.rs", "store/seal.rs", "backend/sqlite/session/connection.rs"]:
            self.assertTrue(unsafe_violations(base / sibling, ffi))
        self.assertFalse(unsafe_violations(base / "lib.rs", "#![deny(unsafe_code)]"))
        self.assertTrue(unsafe_violations(base / "lib.rs", "pub mod store;"))

    def test_a_checkout_under_src_and_crates_folders_is_judged_from_its_root(self):
        ffi = "fn seal() { unsafe { file_control(); } }"
        switch = '#[cfg(feature = "worker-fault")]\nmod fault;'
        files = {
            "engine/crates/layerfs-persistence/src/backend/sqlite/lifecycle/file_control.rs": ffi,
            "engine/crates/layerfs-persistence/src/store/seal.rs": ffi,
            "api/crates/layerfs-api/src/worker/serve.rs": switch,
        }
        with TemporaryDirectory() as directory:
            # the lab mounts a checkout at lab/mnt/<task>/src
            root = Path(directory) / "crates" / "src"
            for relative, source in files.items():
                (root / relative).parent.mkdir(parents=True, exist_ok=True)
                (root / relative).write_text(source)
            found = source_findings(root, sorted(root / relative for relative in files))
        self.assertEqual(
            found,
            [
                (
                    Path("engine/crates/layerfs-persistence/src/store/seal.rs"),
                    1,
                    "unsafe outside the audited module boundary; see core/AGENTS.md",
                )
            ],
        )

    def test_retired_transport_paths_cannot_return(self):
        for relative in (
            "layerfs-api/src/client/call.rs",
            "layerfs-api/src/runtime/owner.rs",
            "layerfs-daemon/src/upstream/owner.rs",
            "layerfs-protocol/src/codec/frame.rs",
            "layerfs-protocol/src/contract/frame.rs",
            "layerfs-protocol/src/native/framing.rs",
            "layerfs-api/core/src/lib.rs",
        ):
            findings = violations(Path("core/crates") / relative, "pub use std::io::Read;")
            self.assertTrue(any("retired host-mediated" in message for _, message in findings), relative)

    def test_536_moved_paths_cannot_return(self):
        for relative in (
            "api/crates/layerfs-api/src/host/sync.rs",
            "api/crates/layerfs-api/src/family/stores.rs",
            "api/crates/layerfs-api/src/fs/read.rs",
            "control/crates/layerfs-inspect/src/calls/table.rs",
            "control/crates/layerfs-inspect/src/host/sync.rs",
            "control/crates/layerfs-inspect/src/operator/mod.rs",
            "engine/crates/layerfs-store-service/src/remote/push.rs",
        ):
            findings = violations(Path(relative), "pub use std::io::Read;")
            self.assertTrue(any("retired by #536" in message for _, message in findings), relative)
        # layerfs-project#107: the call machinery lives in layerfs-api again
        for relative in (
            "api/crates/layerfs-api/src/families/store/push.rs",
            "api/crates/layerfs-api/src/dispatch/table.rs",
        ):
            clean = violations(Path(relative), "pub use std::io::Read;")
            self.assertFalse(any("retired by #536" in message for _, message in clean), relative)

    def test_d11_idle_stop_and_on_demand_start_cannot_return(self):
        for relative in (
            "control/crates/layerfs-inspect/src/machine/worker/idle.rs",
            "engine/crates/layerfs-daemon/src/application/idle.rs",
        ):
            findings = violations(Path(relative), "pub use std::io::Read;")
            self.assertTrue(any("#535 D11" in message for _, message in findings), relative)
        for source in (
            "pub fn serve_until_idle() {}",
            "const IDLE_EXIT_S: u32 = 120;",
            "let x = limits.idle_exit_s;",
            "Start::OnDemand",
            'std::env::var("LAYERFS_WORKER_POWEROFF")',
            "fn guest_stop(self) {}",
        ):
            findings = violations(Path("control/crates/layerfs-inspect/src/common/place.rs"), source)
            self.assertTrue(any("#535 D11" in message for _, message in findings), source)
        # the Store connection reaper is not lifecycle
        reaper = "pub const IDLE: Duration = Duration::from_secs(60); fn close_idle() {}"
        clean = violations(Path("control/crates/layerfs-inspect/src/store/open.rs"), reaper)
        self.assertFalse(any("#535 D11" in message for _, message in clean))

    def test_d11_amendment_admits_only_the_host_daemon_idle_exit(self):
        marker = 'pub const IDLE_EXIT: &str = "LAYERFS_DAEMON_IDLE_EXIT";'
        for relative in (
            "engine/crates/layerfs-daemon/src/application/startup/idle.rs",
            "engine/crates/layerfs-protocol/src/provision/daemon_setup.rs",
        ):
            clean = violations(Path(relative), marker)
            self.assertFalse(any("#535 D11" in message for _, message in clean), relative)
        # anywhere else the marker and an idle.rs are still refused
        for relative in (
            "engine/crates/layerfs-daemon/src/application/connection/slots.rs",
            "control/crates/layerfs-sandbox/src/lifecycle/serve.rs",
        ):
            findings = violations(Path(relative), marker)
            self.assertTrue(any("#535 D11" in message for _, message in findings), relative)
        findings = violations(Path("engine/crates/layerfs-daemon/src/application/idle.rs"), "pub use std::io::Read;")
        self.assertTrue(any("#535 D11" in message for _, message in findings))

    def test_retired_packages_cannot_return(self):
        self.assertEqual(
            RETIRED_PACKAGES,
            (
                "layerfs-server",
                "layerfs-fuse-legacy",
                "layerfs-sandbox-legacy",
                "layerfs-sdk-legacy",
                "layerfs-daemon-legacy",
                "layerfs-bridge-legacy",
                "layerfs-workspace-legacy",
            ),
        )
        for name in RETIRED_PACKAGES:
            findings = violations(Path("core/crates") / name / "src/lib.rs", "pub use std::io::Read;")
            self.assertTrue(any("retired package" in message for _, message in findings), name)
            self.assertTrue(dependency_violations(f'[package]\nname="{name}"\n'), name)

    def test_sdk_source_edges_and_unsafe_boundary(self):
        path = Path("control/crates/layerfs-store/src/data/project/init/worker.rs")
        self.assertFalse(violations(path, "use layerfs_persistence::SqliteHandles;"))
        # #106: what spans entities no longer opens a Store itself
        control_src = Path("control/crates/layerfs-inspect/src/doctor/scan.rs")
        self.assertTrue(violations(control_src, "use layerfs_persistence::SqliteHandles;"))
        self.assertTrue(violations(path, "use layerfs_server::Server;"))
        self.assertTrue(unsafe_violations(path, "unsafe fn extend_lifetime() {}"))
        root = Path("api/crates/layerfs-api/src/lib.rs")
        self.assertTrue(unsafe_violations(root, "mod init;"))
        self.assertFalse(unsafe_violations(root, "#![forbid(unsafe_code)]\nmod init;"))

    def test_sandbox_active_edges_and_unsafe_boundary(self):
        path = Path("control/crates/layerfs-sandbox/src/runtime/dispatch.rs")
        self.assertTrue(unsafe_violations(path, "unsafe fn signal_pid() {}"))
        self.assertFalse(unsafe_violations(Path("control/crates/layerfs-sandbox/src/lib.rs"), "#![deny(unsafe_code)]"))
        self.assertTrue(unsafe_violations(Path("control/crates/layerfs-sandbox/src/lib.rs"), "#![forbid(unsafe_code)]"))
        # #112: the macOS process facts moved with LocalProcess to the bridge;
        # the driver's remaining darwin.rs (mount facts) is no allowance.
        darwin = Path("engine/crates/layerfs-os/src/process/darwin.rs")
        self.assertFalse(unsafe_violations(darwin, "fn f() { unsafe { libc::proc_listallpids(); } }"))
        left = Path("control/crates/layerfs-sandbox/src/backend/process/macos/darwin.rs")
        self.assertTrue(unsafe_violations(left, "fn f() { unsafe { libc::proc_listallpids(); } }"))
        # #833 review: a spawned host worker's descriptors marked close-on-exec
        inherit = Path("engine/crates/layerfs-os/src/process/inherit.rs")
        self.assertFalse(unsafe_violations(inherit, "fn f() { unsafe { command.pre_exec(mark); } }"))
        # layerfs-project#373 review 7: the CLI's handler after a failed signal wait
        exit_on = Path("engine/crates/layerfs-os/src/process/exit_on.rs")
        self.assertFalse(unsafe_violations(exit_on, "fn f() { unsafe { libc::_exit(3) } }"))
        for sibling in ("process/identity.rs", "process/linux.rs", "process/mod.rs", "runtime.rs"):
            with self.subTest(sibling=sibling):
                path = Path("engine/crates/layerfs-os/src") / sibling
                self.assertTrue(unsafe_violations(path, "fn f() { unsafe { call(); } }"))
        bridge_root = Path("engine/crates/layerfs-os/src/lib.rs")
        self.assertFalse(unsafe_violations(bridge_root, "#![deny(unsafe_code)]"))
        self.assertTrue(unsafe_violations(bridge_root, "mod process;"))
        # the second audited file: the namespaces command filter (D-8)
        seccomp = Path("control/crates/layerfs-sandbox/src/backend/namespaces/seccomp.rs")
        self.assertFalse(unsafe_violations(seccomp, "fn f() { unsafe { libc::prctl(22, 2, p); } }"))
        for sibling in (
            "backend/namespaces/linux/mounts.rs",
            "backend/namespaces/network/setup.rs",
            "backend/process/groups.rs",
            "bin/layerfs-sandbox-helper/exec.rs",
        ):
            with self.subTest(sibling=sibling):
                path = Path("control/crates/layerfs-sandbox/src") / sibling
                self.assertTrue(unsafe_violations(path, "fn f() { unsafe { libc::prctl(22, 2, p); } }"))
        # the audited file of one crate is no allowance in another
        other = Path("control/crates/layerfs-machine/src/backend/namespaces/seccomp.rs")
        self.assertTrue(unsafe_violations(other, "fn f() { unsafe { call(); } }"))
        self.assertTrue(
            unsafe_violations(
                Path("control/crates/layerfs-sandbox/src/backend/process/macos/mounts.rs"),
                "fn f() { unsafe { call(); } }",
            )
        )
        # #828: the driver joined the Sandbox entity crate, which hands its
        # daemon a sealed Store (layerfs-persistence) as the entity did.
        prefix = '[package]\nname="layerfs-sandbox"\n[dependencies]\n'
        for dependency in (
            "layerfs-api-core",
            "layerfs-server",
            "layerfs-daemon",
            "layerfs-api",
        ):
            self.assertTrue(dependency_violations(prefix + f'{dependency}={{path="../{dependency}"}}'))
        self.assertTrue(
            dependency_violations(
                '[package]\nname="layerfs-sandbox-legacy"\n[dependencies]\nlayerfs-api-core={path="../layerfs-api/core"}'
            )
        )

    def test_control_layer_edges(self):
        # core < engine < control < api (#535, #101 D-6): an engine crate
        # reaching a control crate is an upward edge, production or dev.
        prefix = '[package]\nname="layerfs-daemon"\n[dependencies]\n'
        findings = dependency_violations(prefix + 'layerfs-sandbox={path="../layerfs-sandbox"}')
        self.assertTrue(any("upward" in message for _, message in findings), findings)
        dev = '[package]\nname="layerfs-daemon"\n[dev-dependencies]\n'
        findings = dependency_violations(dev + 'layerfs-sandbox={path="../layerfs-sandbox"}')
        self.assertTrue(any("upward" in message for _, message in findings), findings)
        self.assertTrue(
            violations(Path("engine/crates/layerfs-daemon/src/commands.rs"), "use layerfs_sandbox::Sandbox;")
        )
        # A control crate may depend on engine and core crates, and on
        # control siblings inside its allowlist.
        self.assertFalse(layer_violations("layerfs-sandbox", "layerfs-daemon", "dependencies"))
        self.assertFalse(layer_violations("layerfs-sandbox", "layerfs-content", "dev-dependencies"))
        self.assertFalse(
            dependency_violations(
                '[package]\nname="layerfs-machine"\n[dependencies]\nlayerfs-home={path="../layerfs-home"}'
            )
        )
        # #828: the entity chain home < machine < store < sandbox < workspace
        # < inspect; a machine never reaches a Sandbox.
        self.assertTrue(
            dependency_violations(
                '[package]\nname="layerfs-machine"\n[dependencies]\nlayerfs-sandbox={path="../layerfs-sandbox"}'
            )
        )
        machine_up = '[package]\nname="layerfs-daemon"\n[dependencies]\n'
        findings = dependency_violations(machine_up + 'layerfs-machine={path="../layerfs-machine"}')
        self.assertTrue(any("upward" in message for _, message in findings), findings)
        # NFS reaches FUSE's kernel ports through mount-ports, never fuse.
        findings = dependency_violations(
            '[package]\nname="layerfs-nfs"\n[dependencies]\nlayerfs-fuse={path="../layerfs-fuse"}'
        )
        self.assertTrue(findings, findings)
        self.assertFalse(
            dependency_violations('[package]\nname="layerfs-nfs"\n[dependencies]\nlayerfs-vfs={path="../layerfs-vfs"}')
        )
        findings = dependency_violations(
            '[package]\nname="layerfs-store-service"\n[dependencies]\nlayerfs-store={path="../../../control/crates/layerfs-store"}'
        )
        self.assertTrue(any("upward" in message for _, message in findings), findings)
        self.assertFalse(
            dependency_violations(
                '[package]\nname="layerfs-store"\n[dependencies]\nlayerfs-store-service={path="../../../engine/crates/layerfs-store-service"}\nlayerfs-persistence={path="../../../engine/crates/layerfs-persistence"}\nlayerfs-storage={path="../../../core/crates/layerfs-storage"}'
            )
        )
        self.assertTrue(
            any(
                "upward" in message for _, message in layer_violations("layerfs-sandbox", "layerfs-api", "dependencies")
            )
        )
        # D-2: the management library is a control crate under layerfs-api.
        self.assertTrue(
            any(
                "upward" in message for _, message in layer_violations("layerfs-inspect", "layerfs-api", "dependencies")
            )
        )
        self.assertFalse(layer_violations("layerfs-api", "layerfs-inspect", "dependencies"))

    def test_bridge_control_reuses_domain_records_without_engine_edges(self):
        prefix = '[package]\nname="layerfs-protocol"\n[dependencies]\n'
        for dependency in ("layerfs-content", "layerfs-history"):
            self.assertFalse(dependency_violations(prefix + f'{dependency}={{path="../{dependency}"}}'))
        for dependency in ("layerfs-persistence", "layerfs-api", "layerfs-daemon", "layerfs-overlay"):
            self.assertTrue(dependency_violations(prefix + f'{dependency}={{path="../{dependency}"}}'))

    def test_sdk_dependency_edges(self):
        # #536: the call surface reaches records, machines and Stores only
        # through the management library, which holds the old api edges.
        prefix = '[package]\nname="layerfs-api"\n[dependencies]\n'
        self.assertFalse(dependency_violations(prefix + 'layerfs-inspect={path="../layerfs-inspect"}'))
        self.assertFalse(dependency_violations(prefix + 'layerfs-protocol={path="../../layerfs-protocol"}'))
        self.assertTrue(dependency_violations(prefix + 'layerfs-persistence={path="../../layerfs-persistence"}'))
        self.assertTrue(dependency_violations(prefix + 'layerfs-project={path="../../layerfs-project"}'))
        self.assertTrue(
            violations(Path("api/crates/layerfs-api/src/families/store/push.rs"), "use layerfs_project::Init;")
        )
        self.assertFalse(
            violations(Path("api/crates/layerfs-api/src/families/store/push.rs"), "use layerfs_inspect::family;")
        )
        control = '[package]\nname="layerfs-inspect"\n[dependencies]\n'
        self.assertTrue(dependency_violations(control + 'layerfs-persistence={path="../../layerfs-persistence"}'))
        store = '[package]\nname="layerfs-store"\n[dependencies]\n'
        self.assertFalse(dependency_violations(store + 'layerfs-persistence={path="../../layerfs-persistence"}'))
        # rule 5 and the chain: the home knows no entity, an entity never points up
        home = '[package]\nname="layerfs-home"\n[dependencies]\n'
        self.assertTrue(dependency_violations(home + 'layerfs-machine={path="../layerfs-machine"}'))
        # #112: nor any driver; process identity comes from the bridge
        for driver in ("layerfs-sandbox", "layerfs-machine", "layerfs-store"):
            with self.subTest(driver=driver):
                self.assertTrue(dependency_violations(home + f'{driver}={{path="../{driver}"}}'))
        self.assertFalse(
            dependency_violations(home + 'layerfs-protocol={path="../../../engine/crates/layerfs-protocol"}')
        )
        machine = '[package]\nname="layerfs-machine"\n[dependencies]\n'
        self.assertTrue(dependency_violations(machine + 'layerfs-store={path="../layerfs-store"}'))
        sandbox = '[package]\nname="layerfs-sandbox"\n[dependencies]\n'
        self.assertTrue(dependency_violations(sandbox + 'layerfs-inspect={path="../layerfs-inspect"}'))
        self.assertFalse(dependency_violations(sandbox + 'layerfs-store={path="../layerfs-store"}'))
        self.assertTrue(dependency_violations(control + 'layerfs-server={path="../../layerfs-server"}'))
        self.assertFalse(dependency_violations(control + 'layerfs-project={path="../../layerfs-project"}'))
        self.assertTrue(dependency_violations(control + 'layerfs-vfs={path="../../layerfs-vfs"}'))
        self.assertTrue(dependency_violations(control + 'layerfs-api={path="../layerfs-api"}'))
        self.assertTrue(unsafe_violations(Path("control/crates/layerfs-inspect/src/lib.rs"), "pub mod home;"))
        self.assertFalse(
            unsafe_violations(
                Path("control/crates/layerfs-inspect/src/lib.rs"), "#![forbid(unsafe_code)]\npub mod home;"
            )
        )

    def test_daemon_direct_store_and_control_edges_without_host_runtime(self):
        prefix = '[package]\nname="layerfs-daemon"\n[dependencies]\n'
        path = Path("engine/crates/layerfs-daemon/src/bootstrap.rs")
        for dependency in (
            "layerfs-protocol",
            "layerfs-content",
            "layerfs-storage",
            "layerfs-history",
            "layerfs-persistence",
        ):
            with self.subTest(dependency=dependency):
                self.assertFalse(dependency_violations(prefix + f'{dependency}={{path="../{dependency}"}}'))
                self.assertFalse(violations(path, f"use {dependency.replace('-', '_')}::PublicType;"))
        self.assertTrue(dependency_violations(prefix + 'layerfs-server={path="../layerfs-server"}'))
        self.assertTrue(dependency_violations(prefix + 'layerfs-api={path="../layerfs-api"}'))
        self.assertTrue(violations(path, "use layerfs_api::Runtime;"))
        sdk = '[package]\nname="layerfs-api"\n[dependencies]\n'
        self.assertTrue(dependency_violations(sdk + 'layerfs-daemon={path="../../layerfs-daemon"}'))
        self.assertTrue(
            violations(Path("api/crates/layerfs-api/src/families/project/init.rs"), "use layerfs_daemon::Owner;")
        )

    def test_store_service_engine_edges(self):
        prefix = '[package]\nname="layerfs-store-service"\n[dependencies]\n'
        for dependency in ("layerfs-persistence", "layerfs-vfs", "layerfs-overlay", "layerfs-protocol"):
            self.assertFalse(dependency_violations(prefix + f'{dependency}={{path="../{dependency}"}}'))
        for dependency in ("layerfs-daemon", "layerfs-api", "layerfs-fuse", "layerfs-sandbox"):
            self.assertTrue(dependency_violations(prefix + f'{dependency}={{path="../{dependency}"}}'))
        for package in ("layerfs-inspect", "layerfs-daemon"):
            source = f'[package]\nname="{package}"\n[dependencies]\nlayerfs-store-service={{path="../layerfs-store-service"}}\n'
            self.assertFalse(dependency_violations(source))
        self.assertTrue(
            violations(Path("core/crates/layerfs-history/src/lib.rs"), "use layerfs_store_service::history::MAIN;")
        )
        root = Path("engine/crates/layerfs-store-service/src/lib.rs")
        self.assertTrue(unsafe_violations(root, "pub mod store;"))
        self.assertFalse(unsafe_violations(root, "#![forbid(unsafe_code)]\npub mod store;"))
        self.assertFalse(
            dependency_violations(
                '[package]\nname="layerfs-persistence"\n[dependencies]\nlayerfs-telemetry={path="../layerfs-telemetry"}\n'
            )
        )

    def test_workspace_composition_edges_preserve_domain_and_reverse_boundaries(self):
        for package in ("layerfs-api", "layerfs-daemon"):
            source = f'[package]\nname="{package}"\n[dependencies]\nlayerfs-vfs={{path="../layerfs-vfs"}}\n'
            self.assertEqual(bool(dependency_violations(source)), package == "layerfs-api")
            path = (
                Path("api/crates/layerfs-api/src/families/project/init.rs")
                if package == "layerfs-api"
                else Path("engine/crates/layerfs-daemon/src/commands.rs")
            )
            self.assertEqual(bool(violations(path, "use layerfs_vfs::Workspace;")), package == "layerfs-api")
            self.assertTrue(violations(path, "use layerfs_server::Server;"))
        self.assertTrue(
            dependency_violations(
                '[package]\nname="layerfs-vfs"\n[dependencies]\nlayerfs-daemon={path="../layerfs-daemon"}\n'
            )
        )
        self.assertTrue(
            dependency_violations(
                '[package]\nname="layerfs-content"\n[dependencies]\nlayerfs-vfs={path="../layerfs-vfs"}\n'
            )
        )

    def test_cluster1_dependency_edges(self):
        for package in ("layerfs-storage", "layerfs-history", "layerfs-project", "layerfs-content"):
            for dependency in ("layerfs-s3", "layerfs-metadata", "layerfs-vfs", "layerfs-api"):
                for table in ("dependencies", "build-dependencies", "target.'cfg(unix)'.dependencies"):
                    source = f'[package]\nname="{package}"\n[{table}]\nrenamed={{package="{dependency}",path="../{dependency}"}}\n'
                    self.assertTrue(dependency_violations(source))
                source = f'[package]\nname="{package}"\n[dev-dependencies]\n"{dependency}"={{path="../{dependency}"}}\n'
                # Dev edges now obey layers too; project -> workspace stays within
                # engine, while project -> layerfs-api is an upward edge into api.
                self.assertEqual(
                    bool(dependency_violations(source)),
                    not (package == "layerfs-project" and dependency == "layerfs-vfs"),
                )
        self.assertFalse(
            dependency_violations(
                '[package]\nname="layerfs-persistence"\n[dependencies]\nlayerfs-history={path="../layerfs-history"}\n'
            )
        )
        self.assertTrue(
            dependency_violations(
                '[package]\nname="layerfs-persistence"\n[dependencies]\nlayerfs-vfs={path="../layerfs-vfs"}\n'
            )
        )

    def test_project_sqlite_backing_uses_the_owning_provider_boundary(self):
        project = '[package]\nname="layerfs-project"\n[dependencies]\n'
        self.assertFalse(dependency_violations(project + 'layerfs-storage={path="../layerfs-storage"}\n'))
        provider = '[package]\nname="layerfs-persistence"\n[dependencies]\n'
        self.assertFalse(
            dependency_violations(
                provider + 'layerfs-storage={path="../layerfs-storage"}\n' + 'rusqlite={version="=0.40.2"}\n'
            )
        )
        for table in ("dependencies", "build-dependencies", "target.'cfg(target_os = \"linux\")'.dependencies"):
            with self.subTest(table=table):
                source = (
                    f'[package]\nname="layerfs-project"\n[{table}]\ndatabase={{package="rusqlite",version="=0.40.2"}}\n'
                )
                findings = dependency_violations(source)
                self.assertEqual(len(findings), 1)
                self.assertIn("engine dependency in domain layerfs-project -> rusqlite", findings[0][1])
                self.assertIn("SQLite-backed Project acquisition is allowed", findings[0][1])
                self.assertIn("layerfs-persistence", findings[0][1])

    def test_domain_source_component_names(self):
        for folder in ("layerfs-storage", "layerfs-history", "layerfs-content"):
            path = Path("core/crates") / folder / "src" / "implementation.rs"
            self.assertTrue(violations(path, "use layerfs_s3::S3Objects;"))
            self.assertTrue(violations(path, "// layerfs-metadata owns this"))
            self.assertTrue(violations(path, "use layerfs_vfs::Workspace;"))
        path = Path("engine/crates/layerfs-persistence/src/implementation.rs")
        self.assertFalse(violations(path, "use layerfs_storage::port::MetadataStore;"))
        self.assertTrue(violations(path, "use layerfs_s3::S3Objects;"))

    def test_project_store_composition_uses_approved_engine_edges(self):
        path = Path("engine/crates/layerfs-project/src/store/init.rs")
        for dependency in ("layerfs-persistence", "layerfs-protocol"):
            self.assertFalse(violations(path, f"use {dependency.replace('-', '_')}::PublicType;"))
            self.assertFalse(
                dependency_violations(
                    f'[package]\nname="layerfs-project"\n[dependencies]\n{dependency}={{path="../{dependency}"}}'
                )
            )
        self.assertTrue(violations(path, "use layerfs_api::ProjectApi;"))
        self.assertTrue(violations(path, "use layerfs_vfs::Workspace;"))

    def test_storage_encoding_engine_boundary(self):
        for folder in ("encoding", "pack"):
            path = Path("core/crates/layerfs-storage/src") / folder / "read.rs"
            for source in ("use rusqlite::Connection;", "crate::sqlite::lookup::location();"):
                self.assertTrue(violations(path, source))
            self.assertFalse(violations(path, "use crate::source::Source;"))
        self.assertFalse(
            violations(Path("core/crates/layerfs-storage/src/sqlite/source.rs"), "use rusqlite::Connection;")
        )

    def test_product_attributes(self):
        for source in (
            "#[test]\nfn case() {}",
            "#[tokio::test]\nasync fn case() {}",
            "#[cfg(any(unix,\n test))]\nmod checks;",
            '#[cfg(feature = "test-instrumentation")]\nfn inject() {}',
            '#[cfg_attr(feature = "checks", test)]\nfn case() {}',
            "fn f() { if cfg!(any(all(unix), test)) {} }",
            "fn f() { if cfg!(any(\n all(unix),\n test\n)) {} }",
        ):
            with self.subTest(source=source):
                self.assertTrue(violations(Path("scope.rs"), source))
        self.assertFalse(violations(Path("scope.rs"), "#[cfg(unix)]\nfn f() { assert!(true); }"))

    def test_entry_files(self):
        for name in ("lib.rs", "mod.rs"):
            path = Path(name)
            self.assertFalse(violations(path, "// documentation\n" * 200))
            self.assertTrue(violations(path, "// documentation\n" * 201))
            self.assertFalse(violations(path, "mod scope;\npub use scope::Timing;\npub fn run() { scope::run() }"))
            for source in ("pub struct State;", "impl State {}", "fn f() { let value = 1; }", "fn f() { if true {} }"):
                self.assertTrue(violations(path, source))
        self.assertFalse(violations(Path("recording.rs"), "pub struct State;\nimpl State {}"))

    def test_executable_rustdoc(self):
        self.assertTrue(violations(Path("report.rs"), "/// ```rust\n/// let x = 1;\n/// ```"))

    def test_production_file_size_boundary(self):
        for name in ("save.rs", "schema.sql"):
            with self.subTest(name=name):
                source = "\n" * 998 + "final line without newline"
                self.assertFalse(violations(Path(name), source))
                self.assertEqual(violations(Path(name), source + "\nextra")[0][0], 1000)

    def test_unsafe_boundary(self):
        storage = Path("core/crates/layerfs-storage/src")
        audited = storage / "encoding" / "codec.rs"
        elsewhere = storage / "cas" / "store.rs"
        content = Path("core/crates/layerfs-content/src/file/content.rs")
        telemetry = Path("core/crates/layerfs-telemetry/src/timer/recording.rs")
        # The audited module and the lint attribute names never trip the scan.
        self.assertFalse(unsafe_violations(audited, "fn f() { unsafe { call(); } }"))
        self.assertFalse(
            unsafe_violations(elsewhere, "#![deny(unsafe_code)]\n// the word `unsafe` in a comment\nfn f() {}")
        )
        self.assertFalse(unsafe_violations(audited, "unsafe fn parse() {}\nfn code() { let _ = unsafe {}; }"))
        # Unsafe code outside the audited module is rejected, comment or not.
        for path in (elsewhere, content, telemetry):
            for source in (
                "fn f() { unsafe { call(); } }",
                "unsafe fn parse() {}",
                "let value = unsafe { std::ptr::read(&x) };",
                "// `unsafe` spelled in a code-like comment does not matter\nfn f() { let _ = 1; }",
            ):
                with self.subTest(path=path, source=source):
                    if "does not matter" in source:
                        self.assertFalse(unsafe_violations(path, source))
                    else:
                        self.assertTrue(unsafe_violations(path, source))
        # The crate roots must declare their documented lint level.
        for path, attr in (
            (storage / "lib.rs", "#![deny(unsafe_code)]"),
            (content.parents[1] / "lib.rs", "#![forbid(unsafe_code)]"),
            (telemetry.parents[1] / "lib.rs", "#![forbid(unsafe_code)]"),
        ):
            with self.subTest(path=path, attr=attr):
                self.assertTrue(unsafe_violations(path, "pub mod run;\n"))
                self.assertFalse(unsafe_violations(path, attr + "\npub mod run;\n"))
        # Paths outside the three known crates are not judged by this rule.
        self.assertFalse(unsafe_violations(Path("crates/other/src/lib.rs"), "fn f() { unsafe {} }"))
        self.assertFalse(unsafe_violations(Path("scope.rs"), "unsafe fn parse() {}"))

    def test_shipped_sql_and_external_tests_scope(self):
        with TemporaryDirectory() as directory:
            core = Path(directory) / "core"
            names = (
                "src/lib.rs",
                "src/sql/query.sql",
                "sql/schema.sql",
                "tests/case.rs",
                "tests/fixture.sql",
                "examples/demo.rs",
                "benches/save.rs",
            )
            for name in names:
                path = core / "crates" / "store" / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("")
            self.assertEqual(
                [str(p.relative_to(core / "crates" / "store")) for p in production_files(core.parent)],
                ["sql/schema.sql", "src/lib.rs", "src/sql/query.sql"],
            )

    def test_flat_api_product_scope(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            package = root / "api/crates/layerfs-api"
            for name in ("src/lib.rs", "src/fs/read.rs", "tests/route.rs", "examples/demo.rs"):
                path = package / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("")
            (package / "Cargo.toml").write_text('[package]\nname="layerfs-api"\n')
            self.assertEqual(
                [str(p.relative_to(package)) for p in production_files(root)],
                ["src/fs/read.rs", "src/lib.rs"],
            )

    def test_crate_discovery_covers_all_layers_and_unknown_packages(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            expected = []
            for relative, name in (
                ("core/crates/layerfs-content", "layerfs-content"),
                ("engine/crates/layerfs-project", "layerfs-project"),
                ("api/crates/layerfs-node", "layerfs-node"),
                ("api/layerfs-new", "layerfs-new"),
            ):
                package = root / relative
                package.mkdir(parents=True)
                manifest = f'[package]\nname="{name}"\n'
                (package / "Cargo.toml").write_text(manifest)
                expected.append(package)
                self.assertEqual(bool(dependency_violations(manifest)), name == "layerfs-new")
            self.assertEqual(crate_directories(root), sorted(expected))

    def test_skip_sdk_leaves_only_the_sdk_out(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            core = root / "core"
            for path in (
                core / "crates/store/src/lib.rs",
                root / "api/crates/layerfs-node/src/lib.rs",
                root / "api/node/src/index.js",
                root / "api/mcp/src/server.js",
            ):
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("")
            (root / "api/crates/layerfs-node/Cargo.toml").write_text('[package]\nname="layerfs-node"\n')
            for package in ("node", "mcp"):
                (root / "api" / package / "package.json").write_text('{"name":"x"}\n')
            everything = [str(p.relative_to(root)) for p in production_files(core.parent)]
            self.assertIn("api/crates/layerfs-node/src/lib.rs", everything)
            self.assertIn("api/node/src/index.js", everything)
            self.assertIn("api/mcp/src/server.js", everything)
            self.assertEqual(
                [str(p.relative_to(root)) for p in production_files(core.parent, include_sdk=False)],
                ["core/crates/store/src/lib.rs"],
            )

    def test_javascript_packages_are_found_by_manifest(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for name in (
                "api/node/package.json",
                "api/node/src/index.js",
                "api/node/src/deep/values.js",
                "api/node/src/feature.js/index.js",
                "api/mcp/package.json",
                "api/mcp/src/server.js",
                "api/cli/package.json",
                "api/node/test/calls.test.js",
                "api/node/src/node_modules/dep/index.js",
                "api/node/src/index.d.ts",
                "api/tools/src/extra.js",
                "api/node_modules/dep/package.json",
                "api/node_modules/dep/src/index.js",
                "tools/devkit/package.json",
                "tools/devkit/src/plot.js",
            ):
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("")
            self.assertEqual(
                [str(p.relative_to(root)) for p in production_files(root)],
                [
                    "api/mcp/src/server.js",
                    "api/node/src/deep/values.js",
                    "api/node/src/feature.js/index.js",
                    "api/node/src/index.js",
                ],
            )
            self.assertEqual(production_files(root, include_sdk=False), [])

    def test_javascript_packages_obey_the_production_file_limit(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for package, name, lines in (
                ("node", "index.js", 1000),
                ("mcp", "server.js", 1000),
                ("mcp", "tools.js", 999),
            ):
                source = root / "api" / package / "src"
                source.mkdir(parents=True, exist_ok=True)
                (root / "api" / package / "package.json").write_text('{"name":"x"}\n')
                (source / name).write_text("// line\n" * lines)
            reported = {}
            for path in production_files(root):
                reasons = violations(path, path.read_text())
                if reasons:
                    reported[str(path.relative_to(root))] = [line for line, _ in reasons]
            self.assertEqual(reported, {"api/mcp/src/server.js": [1000], "api/node/src/index.js": [1000]})


class BareThreadStart(unittest.TestCase):
    """layerfs-project#213: a thread the OS refuses to start must be the call's refusal, so
    product code never starts one through a path or name that panics on the refusal."""

    def refuses(self, source, lines):
        """`source` holds a bare thread start at exactly `lines` and nothing else the guard refuses."""
        self.assertEqual(violations(Path("spawn.rs"), source), [(line, BARE_SPAWN) for line in lines], source)

    def test_paths_and_imported_names_are_refused_at_their_lines(self):
        for source, lines in (
            ("fn f() {\n    std::thread::spawn(|| {});\n}", [2]),
            ("fn f() {\n    ::std :: thread ::\n        spawn(move || 1);\n}", [3]),
            ("thread::spawn::<_, _>(|| {});", [1]),
            ("use std::thread::spawn;\nfn f() {\n    spawn(|| {});\n}", [3]),
            ("use std::thread::spawn as go;\nlet child = go(|| 1);", [2]),
            ("use std::thread::{scope, spawn as go};\nfn f() { go(|| {}); }", [2]),
            ("use std::{thread::scope, thread::spawn as go};\nfn f() { go(|| {}); }", [2]),
            ("use std::thread::*;\nfn f() { spawn(|| {}); }", [2]),
            ("use std::thread as th;\nth::spawn(|| {});\nth::scope(|s| s.spawn(|| {}));", [2, 3]),
            ("use std::thread as th;\nuse th::spawn;\nfn f() { spawn(|| {}); }", [3]),
            (
                "use std::thread as th;\nuse th::{spawn as go, scope};\nfn f() { go(|| {}); scope(|s| s.spawn(|| {})); }",
                [3],
            ),
            ("use std::thread::spawn;\nfn f() { let start = spawn; start(|| {}); }", [2]),
            ("use std::thread::spawn as go;\nfn f() { let _ = (go,); }", [2]),
            ("fn f() { let start = std::thread::spawn; start(|| {}); }", [1]),
            ("use std::thread::*;\nmod child { use super::spawn as launch; fn f() { launch(|| {}); } }", [2]),
            ("use std::thread::*;\nmod child { use super::*; fn f() { spawn(|| {}); } }", [2]),
            ("use std::thread::*;\nmod child { use super::scope as run; fn f() { run(|s| s.spawn(|| {})); } }", [2]),
            ("fn f() -> std::thread::JoinHandle<()> { return ::std::thread::spawn(|| {}); }", [1]),
            ("use std::thread::spawn as launch;\nfn f() { self::launch(|| {}); }", [2]),
            ("use std::thread::spawn as launch;\nmod sub { use super::*; fn f() { launch(|| {}); } }", [2]),
            ("use std::thread::spawn as launch;\nmod sub { fn f() { super::launch(|| {}); } }", [2]),
            ("use std::thread as th;\nfn f() { self::th::spawn(|| {}); }", [2]),
            ("use std::thread::scope as run;\nfn f() { self::run(|s| s.spawn(|| {})); }", [2]),
            ("use std::thread;\nfn f() { self::thread::spawn(|| {}); }", [2]),
            ("use std::thread;\nmod child { fn f() { let launch = super::thread::spawn; launch(|| {}); } }", [2]),
            (
                "use std::thread;\nmod child { mod thread { pub fn spawn() {} } fn f() { super::thread::spawn(|| {}); } }",
                [2],
            ),
            ("use std::thread;\nfn f() { self::thread::scope(|s| s.spawn(|| {})); }", [2]),
        ):
            with self.subTest(source=source):
                self.refuses(source, lines)
        # another crate's `thread` module, another crate's `spawn`, sibling-module imports,
        # shadowed `let` bindings, a definition, or a bare name that is not imported
        for source in (
            "tokio::thread::spawn(|| {});",
            "crate::thread::spawn(|| {});",
            "foo::std::thread::spawn(|| {});",
            "use tokio::spawn;\nspawn(async {});",
            "use std::thread::*;\nfn spawn() {}",
            "fn f() { let start = spawn; start(|| {}); }",
            "mod a { use std::thread::spawn; }\nmod b { fn spawn() {} fn f() { spawn(); } }",
            "mod a { use std::thread::spawn; }\nfn f() { spawn(|| {}); }",
            "use std::thread::spawn;\nfn f() { let spawn = 1; let _ = spawn; }",
            "mod a { use std::thread as t; fn f() { use tokio as t; t::spawn(async {}); } }",
            "use std::thread::spawn as launch;\nfn f() { fn launch() {} launch(); }",
            "use std::thread::spawn as launch;\nmod sub { fn launch() {} fn f() { launch(); } }",
            "mod thread { pub fn spawn() {} }\nfn f() { thread::spawn(); }",
            "fn f() { use std::thread::spawn as launch; }\nfn g() { self::launch(); }",
            "mod app {\n    mod thread { pub fn spawn() {} }\n    fn f() { thread::spawn(); }\n}",
            "use std::thread;\nmod app {\n    mod thread { pub fn spawn() {} }\n    fn f() { self::thread::spawn(); }\n}",
            "struct thread;\nimpl thread { fn spawn() {} }\nfn f() { thread::spawn(); }",
        ):
            with self.subTest(source=source):
                self.refuses(source, [])

    def test_a_scope_parameter_spawn_is_refused_inside_its_closure(self):
        for source, lines in (
            ("std::thread::scope(|s| {\n    s.spawn(|| {});\n});", [2]),
            ("std::thread::scope(|workers| {\n    workers\n        .spawn(|| {});\n});", [3]),
            ("thread::scope(move |s: &_| s.spawn::<_>(|| 1));", [1]),
            ("std::thread::scope(move |s: &'scope Scope<'scope>| s.spawn(|| {}));", [1]),
            (
                "std::thread::scope(|workers| -> Result<u128, Failure> {\n    workers.spawn(move || 1);\n})",
                [2],
            ),
            ("std::thread::scope(|s| { let wrap = |s: &Other| -> u8 { s.spawn(|| {}); 0 }; s.spawn(|| {}); });", [1]),
            ("std::thread::scope(|s| s.spawn(|| {}));", [1]),
            ("std::thread::scope(|s| -> () { s.spawn(|| {}) });", [1]),
            ("use std::thread::{scope as run, Builder};\nrun(|s| s.spawn(|| {}));", [2]),
            ("use std::thread::{scope, spawn};scope(|s| s.spawn(|| {}));spawn(|| {});", [1]),
            ("std::thread::Scope::spawn(&scope, || {});", [1]),
            (
                "std::thread::scope(|s| {\n    std::thread::scope(|inner| inner.spawn(|| {}));\n    s.spawn(|| {});\n});",
                [2, 3],
            ),
            # parentheses around closure, expression `else` branch, or inner shadowed closure
            ("std::thread::scope((|s| s.spawn(|| {})));", [1]),
            ("std::thread::scope((move |s| s.spawn(|| {})));", [1]),
            ("fn f(b: bool) { std::thread::scope(|s| if b {} else { s.spawn(|| {}); }); }", [1]),
            ("std::thread::scope((|s| if true {} else { s.spawn(|| {}); }));", [1]),
            (
                'std::thread::scope(|s| {\n    let s = { s.spawn(|| {}); Command::new("true") };\n    s.spawn();\n});',
                [2],
            ),
            # a closure inside that binds the same name again is not the scope
            ("std::thread::scope(|s| {\n    let other = |s: &Other| s.spawn(|| {});\n    s.spawn(|| {});\n});", [3]),
        ):
            with self.subTest(source=source):
                self.refuses(source, lines)
        # `spawn_scoped` answers the refusal; outside the closure, another scope's, a `let`/`for`
        # shadowed binding's, or a process's `spawn` is not a std thread start
        for source in (
            "std::thread::scope(|s| s.spawn_scoped(|| {}));",
            "std::thread::scope(|s| { let thread = Builder::new().spawn_scoped(s, || {}); });",
            "std::thread::scope(|_| {});",
            "std::thread::scope(run);",
            "std::thread::scope(|s| {});\ns.spawn(|| {});",
            'let scope = Command::new("true");\nscope.spawn()?;',
            'let workers = Command::new("true");\nworkers.spawn()?;',
            'std::thread::scope(|s| { let s = Command::new("true"); s.spawn()?; });',
            'std::thread::scope(|s| { let mut s = Command::new("true"); s.spawn()?; });',
            "std::thread::scope(|s| { for s in cmds { s.spawn()?; } });",
            "std::thread::scope(|s| { if let Some(s) = opt { s.spawn()?; } });",
            "std::thread::scope(|s| { fn helper(s: &Command) { s.spawn(); } });",
            "rayon::scope(|s| s.spawn(|_, _| {}));",
            "tokio::thread::scope(|s| s.spawn(async {}));",
            "fn scope(s: &Scope) { s.spawn(|| {}); }",
            "use std::thread::scope as run;\nfn f() { let run = fake; run(|s| s.spawn(|| {})); }",
            "use std::thread::scope as run;\nfn f(run: &FakeScope) { run(|s| s.spawn(|| {})); }",
            "fn f() { let scope = fake; scope(|s| s.spawn(|| {})); }",
        ):
            with self.subTest(source=source):
                self.refuses(source, [])

    def test_builder_process_and_task_starts_are_allowed(self):
        for source in (
            "std::thread::Builder::new().spawn(|| {})?;",
            'std::thread::Builder::new().name("layerfs-x".into()).spawn_scoped(scope, || {})?;',
            "let builder = std::thread::Builder::new();\nlet thread = builder.spawn(move || {})?;",
            'Command::new("ls").spawn()?;',
            'let mut command = Command::new("ls");\ncommand.spawn()?;',
            "runtime.spawn(async {});",
            "tokio::spawn(async {});",
            "self.spawn(work);",
            "executor.spawn(task);",
        ):
            with self.subTest(source=source):
                self.refuses(source, [])

    def test_comments_and_literals_hold_no_code(self):
        for source in (
            "// std::thread::spawn(|| {})\nfn f() {}",
            "/* std::thread::spawn(|| {}) */ fn f() {}",
            "/* a /* std::thread::spawn(|| {}) */ still a comment */ fn f() {}",
            'fn f() { let text = "std::thread::spawn(|| {})"; }',
            'fn f() { let text = r#"std::thread::spawn(|| {})"#; }',
            'fn f() { let bytes = br#"thread::spawn("#; let raw = br##"s.spawn("##; }',
            'fn f() { let text = cr#"thread::spawn("#; let bytes = b"thread::spawn("; }',
            'fn f() { let text = c"thread::spawn("; }',
            'fn f() { let text = r#################"std::thread::spawn(|| {});"#################; }',
            'fn f() { let text = br#################"std::thread::spawn(|| {});"#################; }',
            'fn f() { let text = cr#################"std::thread::spawn(|| {});"#################; }',
        ):
            with self.subTest(source=source):
                self.refuses(source, [])
        # what a literal or a comment shows neither hides nor adds a start
        for source, lines in (
            ('fn f() { let text = "a\\"} // spawn("; std::thread::spawn(|| {}); }', [1]),
            ('fn f() {\n    let text = r#"{\n    }\n    "#;\n    std::thread::spawn(|| {});\n}', [5]),
            ("fn f() { /* } */ std::thread::spawn(|| {}); // {\n}", [1]),
            (
                "fn f<'a>(x: &'a str) -> char {\n    let quote = '\\'';\n    let newline = b'\\\\';\n    std::thread::spawn(|| {});\n    quote\n}",
                [4],
            ),
            ("fn f() { let r#type = '\\u{1F600}'; std::thread::spawn(|| {}); }", [1]),
        ):
            with self.subTest(source=source):
                self.refuses(source, lines)

    def test_test_only_items_keep_their_marker_finding_alone(self):
        marker = "test-only attribute in product source"
        for source, expected in (
            # an external module ends at its `;`: the product code after it is still read
            ("#[cfg(test)]\nmod foo;\nfn f() {\n    std::thread::spawn(|| {});\n}", [(1, marker), (4, BARE_SPAWN)]),
            (
                "#[cfg(test)]\nmod t {\n    fn a() { std::thread::spawn(|| {}); }\n}\nfn f() { std::thread::spawn(|| {}); }",
                [(1, marker), (5, BARE_SPAWN)],
            ),
            (
                "#[cfg(\n    test\n)]\n#[allow(dead_code)]\nmod t { std::thread::spawn(|| {}); }\nfn f() { std::thread::spawn(|| {}); }",
                [(1, marker), (6, BARE_SPAWN)],
            ),
            ("#[test]\nfn case() { std::thread::spawn(|| {}); }", [(1, marker)]),
            ("#[tokio::test]\nasync fn case() { std::thread::spawn(|| {}); }", [(1, marker)]),
            ("#[cfg(test)]\nfn a<T: Send>() { std::thread::spawn(|| {}); }", [(1, marker)]),
            ("#[cfg(all(test, unix))]\nfn a() { std::thread::spawn(|| {}); }", [(1, marker)]),
            ("#![cfg(test)]\nfn f() { std::thread::spawn(|| {}); }", [(1, marker)]),
            (
                (
                    "#![allow(dead_code)]\n#![cfg(test)]\nfn a() { std::thread::spawn(|| {}); }\n"
                    "fn b() { std::thread::spawn(|| {}); }"
                ),
                [(2, marker)],
            ),
            (
                (
                    "mod t {\n    #![cfg(test)]\n    fn a() { std::thread::spawn(|| {}); }\n"
                    "    fn b() { std::thread::spawn(|| {}); }\n}\nfn after() { std::thread::spawn(|| {}); }"
                ),
                [(2, marker), (6, BARE_SPAWN)],
            ),
            # an import of a test-only module is not in scope for the product code
            (
                "#[cfg(test)]\nmod t { use std::thread::spawn; fn a() { spawn(|| {}); } }\nfn f() { spawn(|| {}); }",
                [(1, marker)],
            ),
            # a statement or an arm: the attribute ends at its `;` or `,`
            (
                "fn f() {\n    #[cfg(test)]\n    let x = std::thread::spawn(|| {});\n    std::thread::spawn(|| {});\n}",
                [(2, marker), (4, BARE_SPAWN)],
            ),
            (
                "fn f() {\n    let x = vec![\n        #[cfg(test)]\n        std::thread::spawn(|| {}),\n        std::thread::spawn(|| {}),\n    ];\n}",
                [(3, marker), (5, BARE_SPAWN)],
            ),
            (
                "fn f(x: u8) {\n    match x {\n        #[cfg(test)]\n        0 => std::thread::spawn(|| {}),\n        _ => std::thread::spawn(|| {}),\n    }\n}",
                [(3, marker), (5, BARE_SPAWN)],
            ),
            # `any(test, …)` and `not(test)` stay reachable from a product build
            (
                '#[cfg(any(test, feature = "checks"))]\nmod m { fn a() { std::thread::spawn(|| {}); } }',
                [(1, marker), (2, BARE_SPAWN)],
            ),
            ("#[cfg(not(test))]\nmod m { fn a() { std::thread::spawn(|| {}); } }", [(1, marker), (2, BARE_SPAWN)]),
        ):
            with self.subTest(source=source):
                self.assertEqual(violations(Path("spawn.rs"), source), expected, source)

    def test_only_production_rust_is_read(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            crate = root / "core" / "crates" / "store"
            for name in (
                "src/lib.rs",
                "src/inner/spawn.rs",
                "sql/schema.sql",
                "tests/case.rs",
                "examples/demo.rs",
                "benches/save.rs",
                "build.rs",
            ):
                path = crate / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text("std::thread::spawn(|| {});\n")
            scanned = {}
            for path in production_files(root):
                lines = [line for line, _ in violations(path, path.read_text())]
                if lines:
                    scanned[str(path.relative_to(root))] = lines
            self.assertEqual(
                scanned, {"core/crates/store/src/inner/spawn.rs": [1], "core/crates/store/src/lib.rs": [1]}
            )
            # the rule reads Rust alone
            self.assertEqual(violations(crate / "sql/schema.sql", "std::thread::spawn(|| {});\n"), [])


class PanicBoundaryTests(unittest.TestCase):
    """layerfs-project#217: the work behind each panic boundary runs inside `catch_unwind`, judged
    in its entry function's body alone."""

    REPOSITORY = Path(__file__).resolve().parents[1]
    NFS = "engine/crates/layerfs-nfs/src/server.rs"
    CONNECTION = "api/crates/layerfs-api/src/worker/connection.rs"
    CALL = "api/crates/layerfs-api/src/dispatch/run/call.rs"
    CALL_JSON = "api/crates/layerfs-api/src/dispatch/run/call_json.rs"
    NODE_CALL = "api/crates/layerfs-node/src/call.rs"
    NODE_CONTROL = "api/crates/layerfs-node/src/control.rs"

    @staticmethod
    def line(source, needle):
        """The line of `needle`'s first occurrence in `source`."""
        return source.count("\n", 0, source.index(needle)) + 1

    # `control.rs` holds two entries; a test that writes `run_reserved` alone keeps this guarded `run_one`
    RUN_ONE = "fn run_one(&self) {\n    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));\n}\n"

    def findings(self, sources, include_sdk=True):
        """The findings on a tree of the live entry files with `sources`, by path, replaced. A
        replaced `control.rs` without its own `fn run_one` gets the guarded `RUN_ONE` after it."""
        sources = dict(sources)
        control = sources.get(self.NODE_CONTROL)
        if control is not None and "fn run_one" not in control:
            sources[self.NODE_CONTROL] = control + self.RUN_ONE
        with TemporaryDirectory() as directory:
            root = Path(directory)
            for relative, *_ in PANIC_BOUNDARIES:
                path = root / relative
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(sources.get(relative, (self.REPOSITORY / relative).read_text()))
            return panic_boundary_violations(root, include_sdk=include_sdk)

    @staticmethod
    def outside(path, line, call, function):
        """The finding of `call` at `line` of `path`: it runs outside `catch_unwind` in `function`."""
        return (path, line, PANIC_ESCAPES.format(call=call, function=function))

    def test_the_repository_passes_with_and_without_the_node_binding(self):
        self.assertEqual(panic_boundary_violations(self.REPOSITORY), [])
        self.assertEqual(panic_boundary_violations(self.REPOSITORY, include_sdk=False), [])

    def test_skip_sdk_still_reads_the_api_calls_and_leaves_the_node_binding_out(self):
        # the entry guard of each file is hollowed out, so its work runs outside it
        hollowed = {}
        for relative in (self.CONNECTION, self.CALL, self.CALL_JSON, self.NODE_CALL, self.NODE_CONTROL):
            live = (self.REPOSITORY / relative).read_text()
            hollowed[relative] = live.replace("catch_unwind(", "unwound(", 1)
            self.assertNotEqual(hollowed[relative], live, relative)
        api = [
            (self.CONNECTION, "|| exchange(server", "exchange(", "serve"),
            (self.CALL, "            scoped(", "scoped(", "call_from"),
            (self.CALL_JSON, "match run(families", "run(", "call_json_with_stop"),
            (self.CALL_JSON, "json::print(&answer)", "json::print(", "call_json_with_stop"),
        ]
        expected = [
            self.outside(relative, self.line(hollowed[relative], needle), call, function)
            for relative, needle, call, function in api
        ]
        self.assertEqual(self.findings(hollowed, include_sdk=False), expected)
        expected.append(
            self.outside(
                self.NODE_CALL,
                self.line(hollowed[self.NODE_CALL], "crate::call_json_cancellable("),
                "call_json_cancellable(",
                "start",
            )
        )
        expected.append(
            (
                self.NODE_CONTROL,
                self.line(hollowed[self.NODE_CONTROL], "fn run_reserved("),
                PANIC_UNGUARDED.format(call="job(", function="run_reserved"),
            )
        )
        self.assertEqual(self.findings(hollowed), expected)

    def test_a_missing_file_or_function_fails_closed(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            self.assertEqual(
                panic_boundary_violations(root, include_sdk=False),
                [
                    (relative, 1, PANIC_MISSING.format(function=function))
                    for relative, function, _, _, node_only in PANIC_BOUNDARIES
                    if not node_only
                ],
            )
            self.assertEqual(
                panic_boundary_violations(root),
                [
                    (relative, 1, PANIC_MISSING.format(function=function))
                    for relative, function, _, _, _ in PANIC_BOUNDARIES
                ],
            )
        for source in (
            "fn connection(stream: TcpStream, shared: &Shared) {}\n",
            "fn serve_record(shared: &Shared, record: &[u8]) -> io::Result<()>;",
            (
                "trait Foo { fn serve_record(shared: &Shared) -> io::Result<()>; }\n"
                "fn unrelated() { catch_unwind(AssertUnwindSafe(|| { answer(); tickets.replied(); })); }\n"
            ),
            (
                "trait Bar { fn run_reserved<J>(&self, job: J) where J: FnOnce() + Send; }\n"
                "fn other() { std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)); }\n"
            ),
            "struct serve_record;\n",
            "fn serve_records(shared: &Shared) {}\n",
        ):
            fn_name = "run_reserved" if "run_reserved" in source else "serve_record"
            relative = self.NODE_CONTROL if fn_name == "run_reserved" else self.NFS
            with self.subTest(source=source):
                # every other entry is the live file, so this one alone is reported
                self.assertEqual(
                    self.findings({relative: source}),
                    [(relative, 1, PANIC_MISSING.format(function=fn_name))],
                )

    def test_comments_and_strings_hold_no_catch_unwind(self):
        serve_record = (
            "// catch_unwind(AssertUnwindSafe(|| answer(shared, record, &mut tickets)))\n"
            "/* catch_unwind(AssertUnwindSafe(|| tickets.replied(&shared.kernel))) */\n"
            "fn serve_record(shared: &Shared, record: &[u8], stream: &mut TcpStream) -> io::Result<()> {\n"
            '    let text = "catch_unwind(AssertUnwindSafe(|| answer(shared, record, &mut tickets)))";\n'
            '    let raw = r#"catch_unwind(AssertUnwindSafe(|| tickets.replied(&shared.kernel)))"#;\n'
            "    let answered = answer(shared, record, &mut tickets);\n"
            "    let released = tickets.replied(&shared.kernel);\n"
            "    send(stream, answered)\n"
            "}\n"
        )
        self.assertEqual(
            self.findings({self.NFS: serve_record}),
            [
                self.outside(self.NFS, 6, "answer(", "serve_record"),
                self.outside(self.NFS, 7, "tickets.replied(", "serve_record"),
            ],
        )

    def test_a_dummy_catch_unwind_beside_the_work_is_refused(self):
        serve_record = (
            "fn serve_record(shared: &Shared, record: &[u8], stream: &mut TcpStream) -> io::Result<()> {\n"
            "    let _ = catch_unwind(|| {});\n"
            "    let answered = answer(shared, record, &mut tickets);\n"
            "    let released = catch_unwind(AssertUnwindSafe(|| {}));\n"
            "    tickets.replied(&shared.kernel);\n"
            "}\n"
        )
        call_json = (
            "fn run(families: &'static [Family]) -> Ran {\n"
            "    let outcome = call_scoped_with_stop(families);\n"
            "    (outcome, false)\n"
            "}\n"
            "pub fn call_json_with_stop(families: &'static [Family], events: &mut dyn FnMut(String))"
            " -> String {\n"
            "    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {}));\n"
            "    let answer = run(families, home, scope, name, args, events, client, stop);\n"
            "    json::print(&answer)\n"
            "}\n"
        )
        start = (
            "pub fn start(&self, request: CallRequest) -> Option<String> {\n"
            "    let run = move || {\n"
            "        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {}));\n"
            "        crate::call_json_cancellable(&name, &args, &mut send)\n"
            "    };\n"
            '    let error = (!self.control.submit(run)).then(|| "closed".to_owned());\n'
            '    Builder::new().name("layerfs-call".into()).spawn(run)\n'
            "}\n"
        )
        run_reserved = (
            "fn run_reserved(&self) {\n"
            "    let job = self.next();\n"
            "    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {}));\n"
            "    job();\n"
            "}\n"
        )
        self.assertEqual(
            self.findings(
                {
                    self.NFS: serve_record,
                    self.CALL_JSON: call_json,
                    self.NODE_CALL: start,
                    self.NODE_CONTROL: run_reserved,
                }
            ),
            [
                self.outside(self.NFS, 3, "answer(", "serve_record"),
                self.outside(self.NFS, 5, "tickets.replied(", "serve_record"),
                self.outside(self.CALL_JSON, 7, "run(", "call_json_with_stop"),
                self.outside(self.CALL_JSON, 8, "json::print(", "call_json_with_stop"),
                self.outside(self.NODE_CALL, 4, "call_json_cancellable(", "start"),
                self.outside(self.NODE_CONTROL, 4, "job(", "run_reserved"),
            ],
        )
        # a guard that never runs the job leaves the entry with nothing inside it
        bare = "fn run_reserved(&self) {\n    let _ = std::panic::catch_unwind(|| {});\n}\n"
        self.assertEqual(
            self.findings({self.NODE_CONTROL: bare}),
            [(self.NODE_CONTROL, 1, PANIC_UNGUARDED.format(call="job(", function="run_reserved"))],
        )

    def test_the_node_job_runs_inside_catch_unwind_in_either_form(self):
        for body in (
            "    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));\n",
            "    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job()));\n",
        ):
            with self.subTest(body=body):
                self.assertEqual(self.findings({self.NODE_CONTROL: "fn run_reserved(&self) {\n" + body + "}\n"}), [])

    def test_a_helper_thread_s_job_runs_inside_catch_unwind_too(self):
        live = (self.REPOSITORY / self.NODE_CONTROL).read_text()
        start = live.index("fn run_one(")
        guarded = "let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));"
        self.assertIn(guarded, live[start:])
        bare = live[:start] + live[start:].replace(guarded, "job();", 1)
        line = bare.count("\n", 0, bare.index("job();", start)) + 1
        self.assertEqual(
            self.findings({self.NODE_CONTROL: bare}), [self.outside(self.NODE_CONTROL, line, "job(", "run_one")]
        )
        self.assertEqual(self.findings({self.NODE_CONTROL: bare}, include_sdk=False), [])

    def test_only_the_entry_function_is_judged(self):
        # a guard in another function, or one that takes a closure built outside it, covers nothing
        serve_record = (
            "fn serve_record(shared: &Shared, record: &[u8], stream: &mut TcpStream) -> io::Result<()> {\n"
            "    let work = || answer(shared, record, &mut tickets);\n"
            "    let answered = catch_unwind(AssertUnwindSafe(work));\n"
            "    let released = tickets.replied(&shared.kernel);\n"
            "    send(stream, answered)\n"
            "}\n"
            "fn guarded(shared: &Shared, record: &[u8]) {\n"
            "    catch_unwind(AssertUnwindSafe(|| answer(shared, record, &mut tickets)));\n"
            "    catch_unwind(AssertUnwindSafe(|| tickets.replied(&shared.kernel)));\n"
            "}\n"
        )
        self.assertEqual(
            self.findings({self.NFS: serve_record}),
            [
                self.outside(self.NFS, 2, "answer(", "serve_record"),
                self.outside(self.NFS, 4, "tickets.replied(", "serve_record"),
            ],
        )

    def test_a_test_only_twin_a_generic_signature_and_a_turbofish_guard(self):
        serve_record = (
            "fn serve_record<T: Reply>(shared: &Shared, record: T, stream: &mut TcpStream) -> io::Result<()>\n"
            "where\n"
            "    T: Reply,\n"
            "{\n"
            "    let answered = catch_unwind::<_, ()>(AssertUnwindSafe(|| answer(shared, &record, &mut tickets)));\n"
            "    let released = catch_unwind(AssertUnwindSafe(|| tickets.replied(&shared.kernel)));\n"
            "    send(stream, answered)\n"
            "}\n"
            "#[cfg(test)]\n"
            "mod checks {\n"
            "    fn serve_record() {}\n"
            "}\n"
        )
        run_reserved = (
            "fn run_reserved<J>(&self, job: J)\n"
            "where\n"
            "    J: FnOnce() + Send,\n"
            "{\n"
            "    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));\n"
            "}\n"
        )
        self.assertEqual(self.findings({self.NFS: serve_record, self.NODE_CONTROL: run_reserved}), [])

    def test_the_helpers_must_hand_the_work_on(self):
        call_json = (
            "fn run(families: &'static [Family]) -> Ran {\n"
            "    let outcome = scoped(families);\n"
            "    (outcome, false)\n"
            "}\n"
            "pub fn call_json_with_stop(families: &'static [Family]) -> String {\n"
            "    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {\n"
            "        let answer = run(families);\n"
            "        json::print(&answer)\n"
            "    }))\n"
            "}\n"
        )
        start = (
            "pub fn start(&self, request: CallRequest) -> Option<String> {\n"
            "    let run = move || std::panic::catch_unwind(std::panic::AssertUnwindSafe("
            "|| crate::call_json_cancellable(&name)));\n"
            '    let taken = (!self.control.submit(run)).then(|| "closed".to_owned());\n'
            '    Builder::new().name("layerfs-call".into()).spawn(run).err().map(|error| error.to_string()).or(taken)\n'
            "}\n"
        )
        unwired = [
            (self.CALL_JSON, 1, PANIC_UNWIRED.format(call="call_scoped_with_stop(", function="run")),
            (self.NODE_CALL, 1, PANIC_UNWIRED.format(call="self.control.submit(", function="start")),
        ]
        self.assertEqual(
            self.findings(
                {
                    self.CALL_JSON: call_json,
                    self.NODE_CALL: start.replace("!self.control.submit(run)", "false"),
                }
            ),
            unwired,
        )
        self.assertEqual(
            self.findings({self.NODE_CALL: start.replace(".spawn(run)", ".spawn(|| {})")}),
            [(self.NODE_CALL, 1, PANIC_UNWIRED.format(call=".spawn(run)", function="start"))],
        )


class LayerBoundaryTests(unittest.TestCase):
    def test_unknown_crate_requires_a_layer(self):
        self.assertTrue(dependency_violations('[package]\nname="layerfs-new"'))
        self.assertFalse(dependency_violations('[package]\nname="layerfs-content"'))

    def test_production_and_build_edges_obey_layers(self):
        for table in ("dependencies", "build-dependencies", "target.'cfg(unix)'.dependencies"):
            for dependency, upward in (("layerfs-telemetry", False), ("layerfs-api", True)):
                source = f'[package]\nname="layerfs-content"\n[{table}]\nrenamed={{package="{dependency}"}}'
                self.assertEqual(bool(dependency_violations(source)), upward)
                if upward:
                    self.assertTrue(any("upward" in reason for _, reason in dependency_violations(source)))

    def test_dev_edges_reject_all_upward_dependencies(self):
        for table in ("dev-dependencies", "target.'cfg(unix)'.dev-dependencies"):
            for name, dependency, upward in (
                ("layerfs-content", "layerfs-storage", False),
                ("layerfs-content", "layerfs-project", True),
                ("layerfs-content", "layerfs-api", True),
                ("layerfs-project", "layerfs-vfs", False),
                ("layerfs-daemon", "layerfs-api", True),
                ("layerfs-vfs", "layerfs-cli", True),
                ("layerfs-api", "layerfs-daemon", False),
                ("layerfs-node", "layerfs-api", False),
                ("layerfs-cli", "layerfs-api", False),
            ):
                with self.subTest(table=table, name=name, dependency=dependency):
                    source = f'[package]\nname="{name}"\n[{table}]\nrenamed={{package="{dependency}"}}'
                    self.assertEqual(bool(dependency_violations(source)), upward)

    def test_core_rejects_sqlite_in_every_dependency_kind(self):
        for table in ("dependencies", "build-dependencies", "dev-dependencies", "target.'cfg(unix)'.dev-dependencies"):
            for name in ("layerfs-content", "layerfs-history", "layerfs-storage", "layerfs-telemetry"):
                source = f'[package]\nname="{name}"\n[{table}]\ndb={{package="rusqlite",version="1"}}'
                self.assertTrue(
                    any("rusqlite dependency in core" in reason for _, reason in dependency_violations(source))
                )
        self.assertFalse(
            dependency_violations('[package]\nname="layerfs-persistence"\n[dev-dependencies]\nrusqlite="1"')
        )

    def test_path_escape_rejects_all_upward_includes(self):
        with TemporaryDirectory() as directory:
            core = Path(directory) / "core"
            packages = {
                core / "crates" / name: name
                for name in (
                    "layerfs-content",
                    "layerfs-storage",
                    "layerfs-daemon",
                    "layerfs-api",
                    "layerfs-store-service",
                )
            }
            content, storage, daemon, api, store_service = packages
            cases = (
                (content / "tests/read.rs", storage / "tests/helper.rs", False),
                (content / "tests/read.rs", api / "tests/helper.rs", True),
                (api / "tests/mount_control.rs", daemon / "tests/support/host_install.rs", False),
                (daemon / "tests/merge_report.rs", api / "tests/support/sdk.rs", True),
                (daemon / "tests/concurrent_commits.rs", api / "tests/support/installed_store.rs", True),
                (daemon / "tests/lane_merge.rs", api / "tests/support/sdk.rs", True),
                (daemon / "tests/other.rs", api / "tests/support/sdk.rs", True),
                (daemon / "tests/merge_report.rs", api / "tests/other.rs", True),
                (daemon / "tests/lane_merge.rs", store_service / "tests/support/sdk.rs", False),
                (api / "tests/remote_store.rs", store_service / "tests/support/sdk.rs", False),
            )
            for path, target, upward in cases:
                source = f'#[path = "{os.path.relpath(target, path.parent)}"]\nmod helper;'
                with self.subTest(path=path, target=target):
                    self.assertEqual(bool(test_path_violations(path, source, packages)), upward)
            # Resolve dot segments and symlinks before finding the destination owner.
            api.mkdir(parents=True)
            alias = core / "alias"
            alias.symlink_to(api, target_is_directory=True)
            path = content / "tests/read.rs"
            source = f'#[path = "{alias}/tests/helper.rs"] mod helper;'
            self.assertTrue(test_path_violations(path, source, packages))


class DurablePersistenceEdges(unittest.TestCase):
    def test_domain_engine_dependencies_are_refused(self):
        for name in ("layerfs-storage", "layerfs-history", "layerfs-project"):
            for engine in ("rusqlite", "postgres", "tokio-postgres"):
                self.assertTrue(dependency_violations(f'[package]\nname="{name}"\n[dependencies]\n{engine}="1"\n'))

    def test_persistence_adapter_accepts_its_domain_edges(self):
        self.assertFalse(
            dependency_violations(
                '[package]\nname="layerfs-persistence"\n[dependencies]\nlayerfs-storage={path="../layerfs-storage"}\nlayerfs-history={path="../layerfs-history"}\n'
            )
        )


class FuserSourcePin(unittest.TestCase):
    REV = "7393bca050fcbd0ed2a03f7e79bec0f8bd9755c4"
    MANIFEST = "engine/crates/layerfs-fuse/Cargo.toml"

    def check(self, spec, root=None, lock_source=None, config=None):
        manifests = {
            self.MANIFEST: {"target": {'cfg(target_os = "linux")': {"dependencies": {"fuser": spec}}}},
            "Cargo.toml": root or {},
        }
        source = lock_source or f"git+{FUSER_GIT}?rev={self.REV}#{self.REV}"
        return fuser_source_violations(manifests, {"package": [{"name": "fuser", "source": source}]}, config or {})

    def test_pinned_fork_revision_passes(self):
        self.assertFalse(self.check({"version": "=0.18.0", "git": FUSER_GIT, "rev": self.REV}))

    def test_floating_local_registry_or_other_sources_are_refused(self):
        for spec in [
            "=0.18.0",
            {"version": "=0.18.0"},
            {"git": FUSER_GIT, "branch": "fuser-0.18.0"},
            {"git": FUSER_GIT, "tag": "v0.18.0-layerfs.1"},
            {"git": FUSER_GIT, "rev": self.REV[:12]},
            {"git": "https://github.com/cberner/fuser.git", "rev": self.REV},
            {"path": "../fuser", "git": FUSER_GIT, "rev": self.REV},
        ]:
            self.assertTrue(self.check(spec), spec)

    def test_overrides_and_lock_drift_are_refused(self):
        spec = {"git": FUSER_GIT, "rev": self.REV}
        self.assertTrue(self.check(spec, root={"patch": {FUSER_GIT: {"fuser": {"path": "../fuser"}}}}))
        self.assertTrue(self.check(spec, root={"patch": {"crates-io": {"alias": {"package": "fuser", "path": "x"}}}}))
        self.assertTrue(self.check(spec, root={"replace": {"fuser:0.18.0": {"path": "../fuser"}}}))
        self.assertTrue(self.check(spec, config={"paths": ["../fuser"]}))
        self.assertTrue(self.check(spec, config={"source": {"fork": {"git": FUSER_GIT, "replace-with": "local"}}}))
        self.assertTrue(self.check(spec, config={"patch": {FUSER_GIT: {"fuser": {"path": "../fuser"}}}}))
        self.assertTrue(self.check(spec, lock_source=f"git+{FUSER_GIT}?branch=fuser-0.18.0#{self.REV}"))
        self.assertTrue(self.check(spec, lock_source="registry+https://github.com/rust-lang/crates.io-index"))
        other = {"dependencies": {"fuser": {"git": FUSER_GIT, "rev": "0" * 40}}}
        self.assertTrue(self.check(spec, root=other))

    def test_repository_pin_passes(self):
        repository = Path(__file__).resolve().parents[1]
        manifests = {name: tomllib.loads((repository / name).read_text()) for name in ("Cargo.toml", self.MANIFEST)}
        lock = tomllib.loads((repository / "Cargo.lock").read_text())
        config = tomllib.loads((repository / ".cargo/config.toml").read_text())
        self.assertFalse(fuser_source_violations(manifests, lock, config))


if __name__ == "__main__":
    unittest.main()

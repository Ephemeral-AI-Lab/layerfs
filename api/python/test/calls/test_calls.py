"""The Python package over the real native module (#533 step 16), compared
with the `layerfs` command, which step 15 compares with Node: every call of
the table is refused the same way, a live Store reads the same both ways,
and `layerfs.aio` makes the same calls as coroutines.

Build first: cargo build -p layerfs-python -p layerfs-cli, then copy
target/debug/lib_native.(dylib|so) to src/layerfs/_native.abi3.so.
Callback unit tests also run without native artifacts; integration tests then skip.
"""

import asyncio
import importlib.machinery
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import types
import unittest
from pathlib import Path
from unittest.mock import patch

HERE = Path(__file__).resolve().parents[1]  # api/python/test
sys.path.insert(0, str(HERE.parent / "src"))

HAS_NATIVE = importlib.machinery.PathFinder.find_spec("layerfs._native", [str(HERE.parent / "src/layerfs")]) is not None
if HAS_NATIVE:
    import layerfs
    from layerfs import aio
    from layerfs._values import decode
else:
    # Load the real aio module with private import stubs, without pretending a
    # native binding is available or exercising native calls against a mock.
    layerfs = None
    families = ["project", "branch", "commit", "file", "sandbox", "workspace", "machine", "store", "backup", "logs"]
    package = types.ModuleType("_layerfs_aio_unit")
    package.__path__ = []
    dependencies = {
        package.__name__: package,
        f"{package.__name__}._client": types.SimpleNamespace(
            _FUNCTION="function",
            FAMILIES=families,
            TABLE=[],
            Client=lambda home, scope: None,
            Family=lambda name: None,
            _streamed=lambda handlers: None,
        ),
        f"{package.__name__}._errors": types.SimpleNamespace(LayerFSError=Exception),
    }
    spec = importlib.util.spec_from_file_location(f"{package.__name__}.aio", HERE.parent / "src/layerfs/aio.py")
    aio = importlib.util.module_from_spec(spec)
    with patch.dict(sys.modules, dependencies):
        spec.loader.exec_module(aio)

ROOT = HERE.parent.parent.parent
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
COMMAND = (ROOT / TARGET if not TARGET.is_absolute() else TARGET) / "debug" / "layerfs"

REFUSING = {"project": "nosuch/x", "name": "Bad!", "text": "/x", "json": [], "content": "x", "int": 1, "size": "1G", "image": "alpine:3"}


def temp(tag):
    path = tempfile.mkdtemp(prefix=f"layerfs-py-{tag}-")
    os.chmod(path, 0o700)
    return path


def shell(home, words, data=b""):
    run = subprocess.run(
        [str(COMMAND), *words],
        input=data if isinstance(data, bytes) else data.encode(),
        capture_output=True,
        env={**os.environ, "LAYERFS_ROOT": home},
        timeout=60,
        check=False,
    )
    if run.returncode == 0:
        return {"status": 0, "value": decode(run.stdout.decode())}
    lines = run.stderr.decode().strip().splitlines()
    last = lines[-1]
    if last.startswith("{"):
        return {"status": run.returncode, "refused": decode(last)}
    # a wrong command line (V22): the `layerfs: ...` message, then the call's
    # usage line and where its help is
    said = next((line for line in lines if line.startswith("layerfs: ")), last)
    return {"status": run.returncode, "refused": said}


def python(lfs, family, call, positionals):
    try:
        return {"value": getattr(getattr(lfs, family), call)(*positionals)}
    except layerfs.LayerFSError as error:
        # the refusal as the library answers it, which the command prints as
        # one JSON line: `error` and `message`, `fix` when there is one, then
        # the fields the next call needs
        refused = {"error": error.error, "message": error.message}
        if error.fix is not None:
            refused["fix"] = error.fix
        return {"refused": {**refused, **error.fields}}


class AsyncCallbacks(unittest.IsolatedAsyncioTestCase):
    async def fast_completion(self, fail=False, callback_error=False):
        loop = asyncio.get_running_loop()
        loop_thread = threading.get_ident()
        original_schedule = loop.call_soon_threadsafe
        original_to_thread = asyncio.to_thread
        held, seen, errors = [], [], []
        held_lock = threading.Lock()
        returned = asyncio.Event()

        def schedule(callback, *args, context=None):
            if getattr(callback, "__name__", None) == "deliver":
                with held_lock:
                    held.append((callback, args))
                return None
            return original_schedule(callback, *args, context=context)

        async def to_thread(*args, **kwargs):
            try:
                return await original_to_thread(*args, **kwargs)
            finally:
                returned.set()

        def sync(on_progress):
            for i in range(100):
                on_progress(i)
            if fail:
                raise ValueError("worker failed")
            return "done"

        def on_progress(value):
            seen.append((threading.get_ident(), value))
            if callback_error and value == 50:
                raise ValueError("callback failed")

        previous_handler = loop.get_exception_handler()
        loop.set_exception_handler(lambda loop, context: errors.append(context["exception"]))
        try:
            with patch.object(loop, "call_soon_threadsafe", schedule), patch.object(asyncio, "to_thread", to_thread):
                task = asyncio.create_task(aio._coroutine(sync, ["on_progress"])(on_progress=on_progress))
                try:
                    await asyncio.wait_for(returned.wait(), 5)
                    # The worker's result is already available, but its progress
                    # deliveries are deliberately held until after that result.
                    self.assertFalse(task.done(), "the call must wait for queued progress")
                    with held_lock:
                        callbacks = list(held)
                    self.assertEqual(len(callbacks), 100)
                    for callback, args in callbacks:
                        original_schedule(callback, *args)
                    if fail:
                        with self.assertRaisesRegex(ValueError, "worker failed"):
                            await asyncio.wait_for(task, 5)
                    else:
                        self.assertEqual(await asyncio.wait_for(task, 5), "done")
                    self.assertEqual(seen, [(loop_thread, i) for i in range(100)])
                    self.assertEqual(
                        [str(error) for error in errors], ["callback failed"] if callback_error else []
                    )
                finally:
                    if not task.done():
                        task.cancel()
                    await asyncio.gather(task, return_exceptions=True)
        finally:
            loop.set_exception_handler(previous_handler)

    async def test_fast_completion_drains_progress_in_order_on_the_loop(self):
        await self.fast_completion()

    async def test_worker_error_also_drains_progress(self):
        await self.fast_completion(fail=True)

    async def test_callback_error_does_not_block_drain(self):
        await self.fast_completion(callback_error=True)

    async def test_concurrent_producers_preserve_each_threads_order(self):
        loop_thread = threading.get_ident()
        seen = []

        def sync(on_progress):
            def produce(producer):
                for i in range(100):
                    on_progress((producer, i))

            threads = [threading.Thread(target=produce, args=(i,)) for i in range(4)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join(5)
                if thread.is_alive():
                    raise TimeoutError("progress producer did not stop")
            return "done"

        result = await asyncio.wait_for(
            aio._coroutine(sync, ["on_progress"])(on_progress=lambda value: seen.append((threading.get_ident(), value))),
            10,
        )
        self.assertEqual(result, "done")
        self.assertEqual(len(seen), 400)
        self.assertEqual({thread for thread, _ in seen}, {loop_thread})
        for producer in range(4):
            self.assertEqual([i for _, (source, i) in seen if source == producer], list(range(100)))

    async def test_cancel_while_worker_runs_drops_queued_and_later_progress(self):
        loop = asyncio.get_running_loop()
        started, finished = asyncio.Event(), asyncio.Event()
        release = threading.Event()
        seen, held = [], []
        held_lock = threading.Lock()
        original_schedule = loop.call_soon_threadsafe

        def schedule(callback, *args, context=None):
            if getattr(callback, "__name__", None) == "deliver":
                with held_lock:
                    held.append((callback, args))
                return None
            return original_schedule(callback, *args, context=context)

        def sync(on_progress):
            try:
                on_progress("queued")
                loop.call_soon_threadsafe(started.set)
                if not release.wait(5):
                    raise TimeoutError("worker was not released")
                on_progress("after cancellation")
            finally:
                loop.call_soon_threadsafe(finished.set)

        with patch.object(loop, "call_soon_threadsafe", schedule):
            task = asyncio.create_task(aio._coroutine(sync, ["on_progress"])(on_progress=seen.append))
            try:
                await asyncio.wait_for(started.wait(), 5)
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(task, 1)
            finally:
                release.set()
                if not task.done():
                    task.cancel()
                await asyncio.gather(task, return_exceptions=True)
                await asyncio.wait_for(finished.wait(), 5)
            with held_lock:
                callbacks = list(held)
            self.assertEqual(len(callbacks), 1, "later progress was not enqueued")
            for callback, args in callbacks:
                original_schedule(callback, *args)
            barrier = asyncio.Event()
            original_schedule(barrier.set)
            await asyncio.wait_for(barrier.wait(), 5)
            self.assertEqual(seen, [])

    async def test_cancel_during_drain_drops_progress(self):
        loop = asyncio.get_running_loop()
        returned = asyncio.Event()
        held, seen = [], []
        held_lock = threading.Lock()
        original_schedule = loop.call_soon_threadsafe
        original_to_thread = asyncio.to_thread

        def schedule(callback, *args, context=None):
            if getattr(callback, "__name__", None) == "deliver":
                with held_lock:
                    held.append((callback, args))
                return None
            return original_schedule(callback, *args, context=context)

        async def to_thread(*args, **kwargs):
            result = await original_to_thread(*args, **kwargs)
            returned.set()
            return result

        def sync(on_progress):
            on_progress("queued")

        with patch.object(loop, "call_soon_threadsafe", schedule), patch.object(asyncio, "to_thread", to_thread):
            task = asyncio.create_task(aio._coroutine(sync, ["on_progress"])(on_progress=seen.append))
            try:
                await asyncio.wait_for(returned.wait(), 5)
                self.assertFalse(task.done())
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(task, 1)
                with held_lock:
                    callbacks = list(held)
                for callback, args in callbacks:
                    callback(*args)
                self.assertEqual(seen, [])
            finally:
                if not task.done():
                    task.cancel()
                await asyncio.gather(task, return_exceptions=True)

    async def test_closed_loop_rejects_progress_without_hanging(self):
        loop = asyncio.get_running_loop()
        original_schedule = loop.call_soon_threadsafe
        attempts = []

        def schedule(callback, *args, context=None):
            if getattr(callback, "__name__", None) == "deliver":
                attempts.append(args)
                raise RuntimeError("Event loop is closed")
            return original_schedule(callback, *args, context=context)

        def sync(on_progress):
            on_progress(1)
            on_progress(2)
            return "done"

        seen = []
        with patch.object(loop, "call_soon_threadsafe", schedule):
            result = await asyncio.wait_for(aio._coroutine(sync, ["on_progress"])(on_progress=seen.append), 5)
        self.assertEqual(result, "done")
        self.assertEqual(attempts, [(1,)])
        self.assertEqual(seen, [])


@unittest.skipUnless(HAS_NATIVE, "NOT_RUN: layerfs._native is not built; Rust compilation is out of scope")
class Calls(unittest.TestCase):
    def same(self, name, from_shell, from_python):
        if "refused" in from_python:
            self.assertEqual(from_shell["status"], 125, name)
            self.assertEqual(from_shell["refused"], from_python["refused"], name)
        else:
            self.assertEqual(from_shell["status"], 0, f"{name}: {from_shell.get('refused')}")
            self.assertEqual(from_shell["value"], from_python["value"], name)

    def test_the_call_log_names_python_and_takes_log_tag(self):
        home = temp("logs")
        lfs = layerfs.client(root=home)
        lfs.store.create("shop")
        lfs.store.list(log_tag="dsh:s1:r1")
        with self.assertRaises(layerfs.LayerFSError):
            lfs.store.get("nope", log_tag="dsh:s1:r2")
        # the call log is `home.log` (`logs.list` until 2.0): a row's short
        # form is its call, its outcome, when, and what went wrong
        self.assertFalse(hasattr(lfs, "logs"))
        short = lfs.home.log(tag="dsh:s1:")
        self.assertEqual(list(short), ["items"])
        self.assertEqual(
            [list(row) for row in short["items"]],
            [["call", "outcome", "logged_at", "error"], ["call", "outcome", "logged_at"]],
        )
        page = lfs.home.log(tag="dsh:s1:", detail=True)
        self.assertIsNone(page["next_cursor"])
        self.assertEqual(
            [(row["call"], row["client"], row["argv"], row["outcome"], row["error"], row["tag"]) for row in page["items"]],
            [
                ("store.get", "python", ["store", "get", "nope"], "refused", "NotFound", "dsh:s1:r2"),
                ("store.list", "python", ["store", "list"], "ok", None, "dsh:s1:r1"),
            ],
        )
        # pages: a cursor carries its filters, and answers no other call's
        first = lfs.home.log(limit=1)
        rest = lfs.home.log(cursor=first["next_cursor"])
        self.assertEqual((len(first["items"]), len(rest["items"]), "next_cursor" in rest), (1, 2, False))
        with self.assertRaises(layerfs.LayerFSError) as caught:
            lfs.home.log(cursor=first["next_cursor"], call="store.get")
        self.assertEqual(caught.exception.error, "InvalidInput")
        self.assertEqual(lfs.home.clear_log(), {"ok": True})
        self.assertEqual(lfs.home.clear_log(detail=True), {"ok": True, "outcome": "cleared", "line_count": 0})
        shutil.rmtree(home)

    def test_client_home_is_the_home_family_and_the_client_calls_its_home(self):
        parent = temp("home")
        root = os.path.join(parent, "made")
        home = os.path.join(root, "home")
        lfs = layerfs.client(root=root)
        # a client names a root; the old `home` keyword is refused, not ignored
        with self.assertRaises(TypeError):
            layerfs.client(home=root)
        # the short form: what is wrong and its fix; nothing else
        missing = lfs.home.get()
        self.assertEqual(list(missing), ["home", "state", "version", "reason", "fix"])
        self.assertEqual((missing["state"], missing["reason"], missing["fix"]), ("broken", "missing", "layerfs home init"))
        made = lfs.home.init()
        self.assertEqual(made, {"home": home})
        self.assertEqual(lfs.home.init(detail=True)["outcome"], "unchanged")
        ready = lfs.home.get()
        self.assertEqual(list(ready), ["home", "state", "version", "generation"])
        self.assertEqual(ready["state"], "ready")
        # `detail=True` is the long form: every key, None when it has no value
        long = lfs.home.get(detail=True)
        self.assertEqual(
            list(long),
            ["home", "state", "version", "generation", "reason", "fix", "message", "layout", "mode", "bundle", "daemon", "cache"],
        )
        self.assertEqual((long["reason"], long["fix"], long["layout"], long["mode"]), (None, None, 4, "0700"))
        # `with_` (a keyword in Python, so the trailing underscore) adds the
        # sections asked for, in either form
        tree = lfs.home.get(with_=["tree"])
        self.assertEqual(list(tree["tree"]), ["machines", "stores", "buckets"])
        both = lfs.home.get(detail=True, with_=["platforms", "tree"])
        self.assertIsInstance(both["platforms"]["host"], str)
        self.assertTrue(all("candidates" in row and isinstance(row["ready"], bool) for row in both["platforms"]["items"]))
        with self.assertRaises(layerfs.LayerFSError) as caught:
            lfs.home.get(with_=["live"])
        self.assertEqual(caught.exception.error, "InvalidInput")
        self.assertIn("takes platforms, tree", caught.exception.message)
        with self.assertRaises(layerfs.LayerFSError) as caught:
            lfs.home.init(with_=["tree"])
        self.assertIn("takes no section", caught.exception.message)
        with self.assertRaises(layerfs.LayerFSError) as caught:
            lfs.home.get(detail="yes")
        self.assertIn("`detail` must be true or false", caught.exception.message)
        shutil.rmtree(parent)

    def test_the_table(self):
        self.assertEqual(
            layerfs.FAMILIES,
            ["home", "project", "branch", "commit", "file", "sandbox", "workspace", "machine", "store", "backup"],
        )
        self.assertEqual(len(layerfs.TABLE), 85)
        for spec in layerfs.TABLE:
            self.assertTrue(callable(getattr(getattr(layerfs, spec["family"]), spec["call"])))
        # the options of `branch publish` (2.0 row: at, expected, force) are in
        # the table the Python front end is built from, so `publish(expected=...)`
        # is a keyword option rather than an unknown one (#691)
        publish = next(
            spec
            for spec in layerfs.TABLE
            if (spec["family"], spec["call"]) == ("branch", "publish")
        )
        self.assertEqual(
            [(opt["name"], opt["kind"], opt["optional"]) for opt in publish["options"]],
            [
                ("at", "name", True),
                ("expected", "name", True),
                ("force", "bool", True),
            ],
        )
        with self.assertRaises(layerfs.LayerFSError) as caught:
            layerfs.client(root=temp("bogus")).store.get("shop", bogus=1)
        self.assertEqual(caught.exception.code, "InvalidInput")

    @unittest.skipUnless(COMMAND.exists(), "the layerfs command is not built")
    def test_every_call_is_refused_as_the_command_refuses_it(self):
        home = temp("refused")
        lfs = layerfs.client(root=home)
        # home.init would say `created` only to the first front end
        lfs.home.init()
        for spec in layerfs.TABLE:
            args = [a for a in spec["args"] if not a["optional"]]
            positionals = [REFUSING[a["kind"]] for a in args]
            words, data = [spec["family"], spec["call"]], b""
            for arg, value in zip(args, positionals):
                if arg["kind"] == "content":
                    data = value
                elif arg["kind"] == "json":
                    data = json.dumps(value)
                else:
                    words.append(str(value))
            name = f"{spec['family']}.{spec['call']}"
            from_python = python(lfs, spec["family"], spec["call"], positionals)
            if any(o.get("required") for o in spec["options"]):
                # a missing required option: the shell judges the line itself
                # (exit 2, nothing called); the package's call is refused
                from_shell = shell(home, words, data)
                self.assertEqual(from_shell["status"], 2, name)
                self.assertIn(" is required", from_shell["refused"], name)
                self.assertEqual(from_python["refused"]["error"], "InvalidInput", name)
                continue
            self.same(name, shell(home, words, data), from_python)
        shutil.rmtree(home)

    @unittest.skipUnless(COMMAND.exists(), "the layerfs command is not built")
    def test_a_live_store_reads_the_same_both_ways(self):
        home, folder = temp("live"), temp("folder")
        Path(folder, "README.md").write_text("hello python\n")
        lfs = layerfs.client(root=home)
        lfs.store.create("shop")
        progress = []
        made = lfs.project.init("shop/api", folder, on_progress=progress.append, detail=True)
        self.assertEqual(made["project"], "shop/api")
        lfs.branch.fork("shop/api", "agent", "main")
        lfs.file.write("shop/api", "agent", "/b.bin", b"\x00\xff\x01", message="bytes")
        lfs.file.write("shop/api", "agent", "/a.txt", "from python\n")
        self.assertEqual(lfs.file.stat("shop/api", "agent", "/b.bin")["size"], 3)
        for family, call, *positionals in [
            ["store", "get", "shop"],
            ["project", "get", "shop/api"],
            ["branch", "list", "shop/api"],
            ["commit", "list", "shop/api", "agent"],
            ["file", "read", "shop/api", "agent", "/a.txt"],
            ["file", "read", "shop/api", "agent", "/b.bin"],
            ["file", "list", "shop/api", "agent", "/"],
            ["file", "grep", "shop/api", "agent", "hello", "/"],
            ["commit", "diff", "shop/api", "agent"],
        ]:
            self.same(
                f"{family}.{call}", shell(home, [family, call, *positionals]), python(lfs, family, call, positionals)
            )
        # a Commit id as `at` reads that history, and a folder scope
        first = lfs.commit.list("shop/api", "agent")["items"][-1]["commit"]
        self.assertEqual(lfs.file.read("shop/api", "agent", "/README.md", at=first)["text"], "hello python\n")
        scoped = layerfs.client(root=home, scope={"project": "shop/api", "folder": "/web"})
        with self.assertRaisesRegex(layerfs.LayerFSError, "out of scope: path"):
            scoped.file.stat("shop/api", "main", "/README.md")
        # a scope covers its project's files, Branches and Workspaces only
        with self.assertRaisesRegex(layerfs.LayerFSError, "out of scope: store.remove"):
            scoped.store.remove("shop")
        with self.assertRaisesRegex(layerfs.LayerFSError, "out of scope: project"):
            scoped.file.stat("shop/other", "main", "/web/a")
        lfs.store.get("shop")
        shutil.rmtree(home)
        shutil.rmtree(folder)

    def test_aio_makes_the_same_calls_as_coroutines(self):
        home = temp("aio")
        lfs = aio.client(root=home)

        async def run():
            await lfs.store.create("one")
            await asyncio.gather(lfs.store.create("two"), lfs.store.create("three"))
            return await lfs.store.list()

        listed = asyncio.run(run())
        self.assertEqual(sorted(s["store"] for s in listed["items"]), ["one", "three", "two"])
        shutil.rmtree(home)

    def test_aio_functions_run_on_the_loop_before_the_call_returns(self):
        home = temp("aio-loop")
        lfs = aio.client(root=home)
        seen = []

        async def run():
            await lfs.store.create("shop")
            # a move sends its first progress event, then finds no machine
            try:
                await lfs.store.move("shop", "nosuch", on_progress=lambda p: seen.append((threading.get_ident(), p)))
            except layerfs.LayerFSError as error:
                return threading.get_ident(), error.code, list(seen)
            return None

        loop_thread, code, at_return = asyncio.run(run())
        self.assertEqual(code, "NotFound")
        self.assertEqual([p["phase"] for _, p in at_return], ["check"], "delivered before the call returned")
        self.assertEqual({thread for thread, _ in at_return}, {loop_thread}, "on the loop's thread")
        shutil.rmtree(home)

    def test_a_cancelled_aio_call_stops_its_functions_and_the_call_runs_to_its_end(self):
        home, folder = temp("aio-cancel"), temp("aio-cancel-folder")
        for i in range(5000):
            Path(folder, f"f{i}.txt").write_text(f"file {i}\n")
        lfs = aio.client(root=home)
        seen = []

        async def run():
            await lfs.store.create("shop")
            loop = asyncio.get_running_loop()
            first = asyncio.Event()

            def on_progress(progress):
                seen.append(progress)
                # wakes the loop from any thread
                loop.call_soon_threadsafe(first.set)

            task = asyncio.create_task(lfs.project.init("shop/api", folder, on_progress=on_progress))
            await asyncio.wait_for(first.wait(), 60)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            at_cancel = len(seen)
            # the native call runs on to its end on its thread
            await asyncio.get_running_loop().shutdown_default_executor()
            await asyncio.sleep(0.2)
            return at_cancel

        at_cancel = asyncio.run(run())
        self.assertGreaterEqual(at_cancel, 1)
        self.assertEqual(len(seen), at_cancel, "no function ran after the cancel")
        self.assertEqual(layerfs.client(root=home).project.get("shop/api", detail=True)["project"], "shop/api")
        shutil.rmtree(home)
        shutil.rmtree(folder)

    @unittest.skipUnless(os.environ.get("LAYERFS_DAEMON") and COMMAND.exists(), "NOT_RUN: LAYERFS_DAEMON unset")
    def test_exec_output_through_functions_and_stream_without_them(self):
        home, folder = temp("stream"), temp("stream-folder")
        Path(folder, "README.md").write_text("streamed\n")
        lfs = layerfs.client(root=home)
        lfs.store.create("shop")
        daemon = [str(COMMAND), "machine", "update", ("macos-host" if sys.platform == "darwin" else "linux-host"), "--daemon", os.environ["LAYERFS_DAEMON"]]
        updated = subprocess.run(daemon, env={**os.environ, "LAYERFS_ROOT": home}, capture_output=True, timeout=30)
        self.assertEqual(updated.returncode, 0, updated.stderr)
        lfs.project.init("shop/api", folder)
        lfs.branch.fork("shop/api", "dev", "main")
        lfs.sandbox.create("s1", machine=("macos-host" if sys.platform == "darwin" else "linux-host"))
        ws = None
        try:
            ws = lfs.workspace.mount("shop/api", "dev", sandbox="s1")["workspace"]
            out, err = [], []
            ran = lfs.workspace.exec(ws, "cat README.md; echo oops >&2", stdout=out.append, stderr=err.append)
            self.assertEqual(ran["exit_code"], 0)
            # output is text when it is UTF-8, else bytes
            self.assertEqual("".join(out), "streamed\n")
            self.assertEqual("".join(err), "oops\n")
            # stream=True and no functions: this process's own stdout and stderr
            script = (
                "import sys; sys.path.insert(0, sys.argv[1]); import layerfs; "
                "layerfs.client().workspace.exec(sys.argv[2], 'cat README.md; echo oops >&2', stream=True)"
            )
            child = subprocess.run(
                [sys.executable, "-c", script, str(HERE.parent / "src"), ws],
                env={**os.environ, "LAYERFS_ROOT": home},
                capture_output=True,
                timeout=60,
            )
            self.assertEqual(child.returncode, 0, child.stderr)
            self.assertEqual(child.stdout, b"streamed\n")
            self.assertEqual(child.stderr, b"oops\n")
        finally:
            if ws:
                lfs.workspace.unmount(ws)
            lfs.sandbox.remove("s1")
            shutil.rmtree(home)
            shutil.rmtree(folder)



class Refusals(unittest.TestCase):
    def test_a_refusal_has_its_public_code_its_fix_and_in_the_long_form_its_detail(self):
        home = temp("refusal")
        lfs = layerfs.client(root=home)
        lfs.store.create("shop")
        with self.assertRaises(layerfs.LayerFSError) as caught:
            lfs.file.read("shop/nope", "main", "/a")
        short = caught.exception
        # `code` stays, and is the public code; `error` is the same word
        self.assertEqual((short.code, short.error, short.fix, short.detail), ("NotFound", "NotFound", None, None))
        with self.assertRaises(layerfs.LayerFSError) as caught:
            lfs.file.read("shop/nope", "main", "/a", detail=True)
        self.assertEqual(caught.exception.error, "NotFound")
        self.assertEqual(caught.exception.detail, {"code": "NoSuchProject"})
        # the fields the next call needs are attributes of the error
        made = layerfs.LayerFSError.from_refusal(
            {"error": "Conflict", "message": "the head moved", "fix": "layerfs branch get shop/api main", "commit": "12d1"}
        )
        self.assertEqual((made.error, made.fix, made.commit, made.fields), ("Conflict", "layerfs branch get shop/api main", "12d1", {"commit": "12d1"}))
        shutil.rmtree(home)


if __name__ == "__main__":
    unittest.main()

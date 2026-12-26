"""One WSL operation. Keep the SQLite Store and every opener in this kernel."""

import json
import os
import re
import stat
import subprocess
import sys
from pathlib import Path

bindir, key, caller, mode, verb, *args = sys.argv[1:]
if not re.fullmatch("[0-9a-f]{32}", key) or os.getuid() == 0:
    raise SystemExit("SMB needs a private home and non-root WSL user")
os.umask(0o077)
root = Path.home() / (".layerfs-smb-" + key)
if mode not in ("share", "nt"):
    raise SystemExit("invalid SMB access mode")
default = ".local/lib/layerfs-smb/bin" if mode == "nt" else "layerfs/target/debug"
cli = Path(bindir or Path.home() / default) / "layerfs"
if not cli.is_absolute() or not cli.is_file():
    raise SystemExit("missing WSL CLI " + str(cli))
os.environ.update(LAYERFS_ROOT=str(root / "home"), LAYERFS_CALLER=caller)


def call(*words):
    result = subprocess.run([cli, *words, "--json"], check=False, stdout=subprocess.PIPE)
    if result.returncode:
        raise SystemExit(result.stdout.decode("utf-8", "replace") or "WSL operation failed")
    return json.loads(result.stdout)


def mount_workspace(workspace, parent, point, selection):
    # Only MountNamed's explicit lookup refusals prove no Workspace was
    # admitted. A lost reply, generic failure or unrecognized CLI stays
    # unconfirmed even if no mount is visible to this process.
    parent.mkdir()
    point.mkdir()
    command = [cli, "workspace", "mount", *selection, "--host", "--name", parent.name, "--path", str(point), "--detail"]
    result = subprocess.run([*command, "--json"], check=False, capture_output=True)
    if not result.returncode:
        return json.loads(result.stdout)
    message = (result.stderr or result.stdout).decode("utf-8", "replace").strip()
    # The Linux CLI writes its structured refusal to stderr and exits
    # 125. An exit of 1 from a wrapper is not a CLI acknowledgement.
    if result.returncode == 125 and not result.stdout:
        try:
            error = json.loads(result.stderr)
        except ValueError:
            error = None
        if isinstance(error, dict) and error.get("error") == "NotFound":
            detail = error.get("detail")
            if isinstance(detail, dict) and detail.get("code") in ("NoSuchProject", "NoSuchBranch"):
                try:
                    # rmdir also refuses a mount point or unexpected data.
                    point.rmdir()
                    parent.rmdir()
                except OSError as exc:
                    raise SystemExit(f"{message}, WSL cleanup failed: {exc}") from exc
                print(f"refused {workspace} {message}")
                return None
    raise SystemExit(message or "WSL mount failed")


def check_private(folder):
    s = folder.lstat()
    if not stat.S_ISDIR(s.st_mode) or s.st_uid != os.getuid() or s.st_mode & 0o077:
        raise SystemExit("expected a private WSL directory")


def live_workspace_id(workspace, project, branch, point):
    cursor = []
    while True:
        page = call("workspace", "list", "--project", project, "--detail", *cursor)
        for item in page["items"]:
            if item["workspace"] == workspace:
                if item["path"] != str(point) or item["project"] != project or item["branch"] != branch:
                    raise SystemExit("Linux Workspace binding changed")
                return item["id"]
        if not page.get("next_cursor"):
            raise SystemExit("original Linux Workspace unavailable")
        cursor = ["--cursor", page["next_cursor"]]


def source(path):
    if not path.startswith("/"):
        path = subprocess.check_output(["wslpath", "-a", path], text=True).strip()
    path = Path(path).resolve(strict=True)
    if not path.is_dir() or root == path or root.is_relative_to(path):
        raise SystemExit("source must be a directory outside the SMB home")
    return str(path)


def inode_lookup(folder, path, op, *options):
    # Keep a descriptor to the requested object. Never follow a link out
    # of the Workspace. Enumeration is explicit and streams one name at a time.
    parts = path.replace("\\", "/").split("/")
    if any(p in ("", ".", "..") or ":" in p for p in parts):
        raise SystemExit("expected a relative path using the stored spelling")
    fd = os.open(folder, os.O_DIRECTORY | os.O_NOFOLLOW)
    for part in parts:
        child = os.open(part, os.O_PATH | os.O_NOFOLLOW, dir_fd=fd)
        os.close(fd)
        fd = child
        if stat.S_ISLNK(os.fstat(fd).st_mode):
            raise SystemExit("symlink traversal refused")
    before = os.fstat(fd)
    if not stat.S_ISREG(before.st_mode):
        raise SystemExit("expected a regular file")
    if op == "chmod":
        (mode,) = options
        if mode not in ("u+x", "u-x"):
            raise SystemExit("expected u+x or u-x")
        bits = stat.S_IMODE(before.st_mode)
        wanted = bits | stat.S_IXUSR if mode == "u+x" else bits & ~stat.S_IXUSR
        # O_PATH pins the validated regular file even if a writer renames it.
        os.chmod(f"/proc/self/fd/{fd}", wanted)
        if stat.S_IMODE(os.fstat(fd).st_mode) != wanted:
            raise SystemExit("mode change unconfirmed")
        print(f"mode={wanted:o}")
    else:
        print(f"inode={before.st_ino} links={before.st_nlink}")
    if op == "links":

        def fail(err):
            raise err

        count = 0
        for base, dirs, files, parent in os.fwalk(folder, follow_symlinks=False, onerror=fail):
            for name in files:
                row = os.stat(name, dir_fd=parent, follow_symlinks=False)
                if os.path.samestat(before, row):
                    print(json.dumps(os.path.relpath(os.path.join(base, name), folder), ensure_ascii=False))
                    count += 1
        after = os.fstat(fd)
        if count != before.st_nlink or before.st_ctime_ns != after.st_ctime_ns or after.st_nlink != count:
            raise SystemExit("incomplete or changing link set")
    os.close(fd)


if verb == "create":
    image, store = args
    if image.startswith("-") or not (cli.parent.parent / "bundle/linux-x86_64/layerfs-daemon").is_file():
        raise SystemExit("expected a local image and matching Linux x64 daemon bundle")
    image_id = subprocess.check_output(["docker", "image", "inspect", "--format", "{{.Id}}", image], text=True).strip()
    if not re.fullmatch("sha256:[0-9a-f]{64}", image_id):
        raise SystemExit("expected a single local Samba image")
    root.mkdir()
    (root / "home").mkdir()
    (root / "image").write_text(image_id)
    call("store", "create", store, "--machine", "linux-host")
    print(f"created {store} backend=smb sqlite normal WAL")
    sys.exit()

check_private(root)
check_private(root / "home")
if verb == "init":
    project, directory, branch = args
    init = call("project", "init", project, source(directory))
    try:
        call("branch", "fork", project, branch, "main")
    except SystemExit as exc:
        raise SystemExit(f"initialized main, fork failed: {exc}") from exc
    print(f"initialized {project} branch={branch} backend=smb commit={init['commit']}")
elif verb in ("doctor", "verify"):
    print(json.dumps(call("store", verb, *args)))
elif verb == "fork":
    print(json.dumps(call("branch", "fork", *args)))
else:
    token, *args = args
    if not re.fullmatch("lfs-[0-9a-f]{32}", token):
        raise SystemExit("invalid SMB registration")
    workspace = "host:" + token
    parent = root / token
    point = parent / "work"
    if verb == "mount":
        info = mount_workspace(workspace, parent, point, args)
        if info is None:
            sys.exit(0)
        if not os.path.ismount(point) or info["workspace"] != workspace or info["branch"] != args[1]:
            raise SystemExit("unexpected Linux mount")
        record = [*args, point.stat().st_dev, Path("/proc/sys/kernel/random/boot_id").read_text()]
        record.append(info["id"])
        with (parent / "binding").open("x") as stream:
            json.dump(record, stream)
        print(workspace)
    elif verb == "resume":
        check_private(parent)
        if not os.path.ismount(point):
            raise SystemExit("the original FUSE mount is gone")
        record = [*args, point.stat().st_dev, Path("/proc/sys/kernel/random/boot_id").read_text()]
        record.append(live_workspace_id(workspace, *args, point))
        if json.loads((parent / "binding").read_text()) != record:
            raise SystemExit("different Linux mount, branch or kernel")
        running = subprocess.check_output(
            ["docker", "ps", "-a", "--filter", f"name=^/{token}$", "--format", "{{.Names}}"], text=True
        )
        if running.strip():
            raise SystemExit("previous Samba instance has not stopped")
        info = call("workspace", "status", workspace, "--detail")
        if info["state"] != "ready" or info["branch"] != args[1] or info["branch_moved"] or info["pending_merge"]:
            raise SystemExit("Linux Workspace unavailable or base moved")
        print("live binding confirmed")
    elif verb == "serve":
        check_private(parent)
        if not os.path.ismount(point):
            raise SystemExit("workspace is not mounted")
        if mode == "nt":
            try:
                supported = os.getxattr(point, "user.layerfs.capability") == b"smb-acl-v1"
            except OSError as exc:
                raise SystemExit("Linux host needs a daemon built with smb-acl") from exc
            if not supported:
                raise SystemExit("SMB ACL support unavailable")
        setup = subprocess.check_output(["wslpath", "-a", args[0]], text=True).strip()
        image = (root / "image").read_text()
        if not re.fullmatch("sha256:[0-9a-f]{64}", image) or "," in setup:
            raise SystemExit("bad runtime location")
        os.execvp(
            "docker",
            [
                "docker",
                "run",
                "--network",
                "none",
                "--pull",
                "never",
                "--rm",
                "-i",
                "--name",
                token,
                "--hostname",
                "lfssmb",
                "--add-host",
                "lfssmb:127.0.0.1",
                "--mount",
                f"type=bind,source={parent},target=/vol",
                "--mount",
                f"type=bind,source={setup},target=/runtime,readonly",
                "--tmpfs",
                "/run/lfs:mode=0700",
                image,
                "bash",
                "/runtime/serve.sh",
                str(os.getuid()),
                str(os.getgid()),
                mode,
            ],
        )
    elif verb in ("link-info", "links", "chmod"):
        if not os.path.ismount(point):
            raise SystemExit("workspace is not mounted")
        inode_lookup(point, args[0], verb, *args[1:])
    elif verb == "status":
        info = call("workspace", "status", workspace)
        dirty = bool(info.get("changes_count") or info["changes"])
        print(f"dirty={int(dirty)} changes={info.get('changes_count') or len(info['changes'])}")
    elif verb == "commit":
        result = call("workspace", "commit", workspace, *(["-m", args[0]] if args[0] else []))
        print("committed " + result["commit"] if "commit" in result else json.dumps(result))
    elif verb in ("unmount", "discard"):
        call("workspace", "unmount", workspace, *(["--discard"] if verb == "discard" else []))
        point.rmdir()
        (parent / "binding").unlink()
        parent.rmdir()
        print("unmounted")
    else:
        raise SystemExit("unknown SMB operation")

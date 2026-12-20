"""Translate an authorized repository cleanup into exact, reviewable selections."""

from pathlib import Path
import os

from cleanup_state import Refused, ensure_idle, host_bind_path, overlaps


def repository_container(container, repo):
    for mount in container["mounts"]:
        if mount.get("Type") == "bind" and overlaps(host_bind_path(mount["Source"]), repo):
            return True
        if mount.get("Destination") == "/layerfs-store":
            return True
    return False


def cargo_profiles(repo):
    """Find real Cargo targets below the checkout's target/, including nested Linux targets."""
    root = repo / "target"
    if not root.is_dir() or root.is_symlink():
        return
    for base, dirs, files in os.walk(root):
        target = Path(base)
        dirs[:] = [
            d
            for d in dirs
            if d not in {"debug", "release", "registry", "git", "node_modules"} and not (target / d).is_symlink()
        ]
        if len(target.relative_to(root).parts) >= 3:
            dirs[:] = []
        if ".rustc_info.json" in files:
            for profile in ("debug", "release"):
                if (target / profile).is_dir() and not (target / profile).is_symlink():
                    yield target, target / profile


def discover(repo, scope, containers, opened, authorization, caches_only=False, cache_targets=()):
    """User authorization replaces a separate release file, never an activity guard.

    A cache pass selects only Cargo targets the user names (cache_targets): the
    checkout's warm target is kept unless it is released by name.
    """
    if not authorization.strip():
        raise Refused("Discovery needs --authorization recording the user's cleanup instruction")
    named = [Path(p).resolve() for p in cache_targets]
    if caches_only and not named:
        raise Refused("A cache pass releases only targets named with --cache-target; a warm target is kept otherwise")
    scope = {**scope, "actions": list(scope.get("actions", []))}
    scope["authorization"] = authorization
    protected = [Path(p).resolve() for p in scope.get("protected_paths", [])]
    protected_containers = set(scope.get("protected_containers", []))
    skipped = []
    selected = {a.get("path") or a.get("name") for a in scope["actions"]}
    if caches_only:
        for target, profile in cargo_profiles(repo):
            if str(profile) in selected or not any(target.resolve().is_relative_to(n) for n in named):
                continue
            try:
                ensure_idle([profile], protected, containers, opened)
            except Refused as error:
                skipped.append({"kind": "cargo-cache", "path": str(profile), "reason": str(error)})
                continue
            scope["actions"].append(
                {
                    "kind": "cargo-cache",
                    "path": str(profile),
                    "target_root": str(target),
                    "released": True,
                    "owner": "user-authorized cleanup",
                    "reason": authorization,
                }
            )
        return scope, skipped
    for container in containers:
        if container["running"] or container.get("status") not in {"exited", "created"}:
            continue
        if not repository_container(container, repo):
            continue
        if container["id"] in protected_containers or container["name"].lstrip("/") in protected_containers:
            continue
        if any(
            m.get("Type") == "bind" and any(overlaps(host_bind_path(m["Source"]), p) for p in protected)
            for m in container["mounts"]
        ):
            continue
        if container["id"] not in selected:
            scope["actions"].append(
                {
                    "kind": "docker-container",
                    "name": container["id"],
                    "released": True,
                    "owner": "user-authorized cleanup",
                    "reason": authorization,
                }
            )
    # Containers first: removing stopped containers releases their bind mounts.
    scope["actions"].sort(key=lambda action: action["kind"] != "docker-container")
    return scope, skipped

//! What each family, argument and option means, and one example of each
//! call: the words a front end shows beside the call table (the shell's
//! `layerfs help`; the same words suit MCP and the bindings). The meanings
//! follow the SDK reference (`docs/architecture/api/sdk/`). A test checks
//! that every family, argument and option of the table has its words and
//! every call its example.

/// One line on each family.
const FAMILIES: &[(&str, &str)] = &[
    (
        "home",
        "this computer's LayerFS home: its state, call log and doctor",
    ),
    ("project", "projects: files with history, kept in a Store"),
    (
        "branch",
        "Branches: lines of Commits; main moves only by publish",
    ),
    ("commit", "Commits: what a Branch saved, and what differs"),
    (
        "file",
        "read and change a Branch's files; each change is one Commit",
    ),
    (
        "sandbox",
        "Sandboxes: isolated places that run commands; shared, bound to no project",
    ),
    (
        "workspace",
        "Workspaces: a Branch mounted in a Sandbox, run in and committed",
    ),
    ("machine", "machines: where Stores and Sandboxes live"),
    ("store", "Stores: the databases that hold projects"),
    ("backup", "buckets that keep copies of sqlite Stores"),
];

/// A file call's `expected` and `unchanged_since`: checked against the
/// head its private Workspace binds to, and only there; a Commit that lands
/// after the bind merges with the change, and only that merge's conflict
/// refuses the call (`filesystem/change/run.rs`).
const FILE_EXPECTED: &str = "refuse Conflict unless the Branch's head is this Commit when the call starts; a Commit that lands later merges, and refuses Conflict only where it cannot";
const FILE_UNCHANGED_SINCE: &str = "refuse Conflict if a path this call changes differs from this Commit at the head the call starts on; a Commit that lands later merges, and refuses Conflict only where it cannot";

/// What an argument or option means: `(call, name, words)`, where `call`
/// is `family.call` for the words of one call and `*` for the rest.
const ARGS: &[(&str, &str, &str)] = &[
    // positionals of many calls
    ("*", "project", "the project, written <store>/<project>"),
    (
        "*",
        "branch",
        "a Branch of the project; main is the published one",
    ),
    (
        "*",
        "path",
        "an absolute path in the project, such as /src/app.js",
    ),
    (
        "*",
        "commit",
        "a Commit id, or a prefix of 8 or more characters",
    ),
    (
        "*",
        "machine",
        "a machine: macos-host or linux-host, docker, or one `machine create` made",
    ),
    ("*", "store", "a Store, by its name in this home"),
    ("*", "sandbox", "a Sandbox, by name"),
    (
        "*",
        "workspace",
        "a Workspace, written <sandbox>:<name> as `workspace mount` answers",
    ),
    ("*", "bucket", "a connected bucket, by name"),
    (
        "*",
        "image",
        "a Sandbox image: a sha256: digest, a Docker image id or a reference",
    ),
    ("*", "to", "the absolute path it goes to"),
    (
        "*",
        "content",
        "the file's content, from stdin or --from <file>",
    ),
    (
        "*",
        "changes",
        "a JSON list of changes, from stdin or --from <file>",
    ),
    ("*", "command", "one bash command line; quote it"),
    (
        "*",
        "destination",
        "an absolute path on this computer: absent, or an empty folder",
    ),
    (
        "*",
        "folder",
        "an absolute path of a folder on this computer",
    ),
    ("*", "platform", "the VM kind: lima or apple-container"),
    ("*", "ref", "a Branch or a Commit: the side compared to"),
    (
        "*",
        "file",
        "a Store file in the bucket, as `backup list` names it",
    ),
    // options of many calls
    (
        "*",
        "at",
        "read as of this Commit: its id, or a prefix of 8 or more characters",
    ),
    ("*", "limit", "the most rows in one page, 1 to 1000"),
    (
        "*",
        "cursor",
        "the next_cursor of the page before, to read the next page",
    ),
    (
        "*",
        "expected",
        "refuse Conflict unless the Branch's head is this Commit",
    ),
    (
        "*",
        "unchanged_since",
        "refuse Conflict if a path this call changes differs at the head from this Commit",
    ),
    ("*", "message", "the Commit message"),
    (
        "*",
        "on_progress",
        "report progress on stderr while it runs",
    ),
    ("*", "mode", "permission bits in octal, such as 0644"),
    ("*", "depth", "how many levels of a folder a page walks"),
    ("*", "byte_offset", "where a file's window starts"),
    (
        "*",
        "byte_length",
        "the window's length in bytes, at most 1048576",
    ),
    ("*", "exclude", "leave out paths that match this glob"),
    ("*", "cpus", "the VM's processors"),
    ("*", "memory", "the VM's memory, such as 4G"),
    (
        "*",
        "synchronous_commit",
        "off, local, remote_write, on or remote_apply",
    ),
    ("store.connect", "blob_store", "immutable Hybrid namespace, e.g. minio://bucket/prefix"),
    ("store.connect", "blob_config", "private endpoint, region, access key, secret key and optional retention seconds, one per line"),
    // the words of one call
    (
        "project.init",
        "project",
        "the new project, written <store>/<project>, in an existing Store",
    ),
    ("project.init", "timeout", "the time limit in milliseconds"),
    ("project.list", "store", "list only this Store's projects"),
    (
        "project.stats",
        "branch",
        "the Branch counted; main when left out",
    ),
    (
        "project.stats",
        "path",
        "count only below this folder, or this one file, such as /src/app",
    ),
    (
        "project.export",
        "branch",
        "the Branch exported; main when left out",
    ),
    (
        "project.export",
        "at",
        "export this Commit instead of the Branch's head",
    ),
    (
        "project.export",
        "path",
        "export only this folder or file, such as /src/app; a file needs an absent destination",
    ),
    (
        "project.export",
        "build_against",
        "refresh changed file times relative to this Commit or Layer",
    ),
    (
        "*",
        "full",
        "every level below, each node with its own check; else the node and its direct children",
    ),
    (
        "machine.tree",
        "full",
        "every level below; else the machine and what is directly on it",
    ),
    (
        "sandbox.tree",
        "full",
        "every level below; else the Sandbox and its daemons",
    ),
    (
        "store.tree",
        "full",
        "every level below: a project has nothing under it, so the same nodes",
    ),
    (
        "branch.list",
        "prefix",
        "only Branches whose name starts with this text",
    ),
    (
        "branch.list",
        "exclude_prefix",
        "leave out Branches whose name starts with this text",
    ),
    ("branch.fork", "name", "the new Branch"),
    (
        "branch.fork",
        "from",
        "the Branch forked from; main when left out",
    ),
    (
        "branch.fork",
        "at",
        "fork at this Commit instead of the head of <from>",
    ),
    ("branch.merge", "branch", "the Branch merged into"),
    ("branch.merge", "from", "the Branch merged from"),
    (
        "branch.merge",
        "into",
        "write the result to a new Branch of this name; <branch> stays as it is",
    ),
    (
        "branch.merge",
        "units",
        "merge units as JSON: a list of patterns or {name, patterns}",
    ),
    (
        "branch.publish",
        "at",
        "publish this Commit instead of the Branch's head",
    ),
    (
        "branch.publish",
        "expected",
        "refuse Conflict unless main's head is this Commit",
    ),
    (
        "branch.publish",
        "force",
        "publish over what main gained since the Branch forked",
    ),
    (
        "commit.list",
        "at",
        "start at this Commit instead of the Branch's head",
    ),
    (
        "commit.get",
        "branch",
        "refuse unless the Commit is in this Branch's history",
    ),
    (
        "commit.diff",
        "from",
        "the side compared from; the fork point or the parent when left out",
    ),
    (
        "commit.diff",
        "path",
        "only this file, or this folder and what is under it",
    ),
    ("file.read", "line", "the first line read"),
    (
        "file.read",
        "limit",
        "the most lines read, 1 or more; the answer stops at 48 KiB either way",
    ),
    (
        "file.read",
        "offset",
        "the byte offset of --line at a pinned Commit (--at): a next_offset, or 0 for line 1",
    ),
    (
        "file.read",
        "offset_proof",
        "the next_offset_proof that came with a positive offset",
    ),
    (
        "file.list",
        "path",
        "an absolute folder in the project; / is the root",
    ),
    (
        "file.glob",
        "pattern",
        "a glob, such as **/*.ts, more than one allowed; one with a / is matched from / (src/*.ts is /src/*.ts), one without matches a name at any depth",
    ),
    (
        "file.glob",
        "path",
        "the folder searched, given last: a last word that starts with / and holds no *, ? or [; / when left out",
    ),
    (
        "file.glob",
        "patterns",
        "more globs, given positionally in the CLI; a path matches when any glob does",
    ),
    (
        "file.grep",
        "pattern",
        "a regular expression; literal text with --fixed",
    ),
    (
        "file.grep",
        "path",
        "a file or folder searched, more than one allowed; / when left out",
    ),
    (
        "file.grep",
        "include",
        "search only paths that match this glob",
    ),
    (
        "file.grep",
        "ignore_case",
        "match letters of either case; also --ignore-case",
    ),
    ("file.grep", "fixed", "match literal text instead of an expression"),
    ("file.grep", "before_context", "show N lines before a match"),
    ("file.grep", "after_context", "show N lines after a match"),
    ("file.grep", "context", "show N lines on both sides of a match"),
    ("file.grep", "files_only", "show each matching path once"),
    ("file.grep", "count", "count matching lines in each matching file"),
    ("file.grep", "paths", "additional absolute paths, given positionally in the CLI"),
    (
        "file.history",
        "traversal",
        "provenance follows the path into the Branches it came from; branch stays on this one",
    ),
    (
        "file.apply",
        "changes",
        "a unified diff with --patch, else a JSON list of changes (see Input); from stdin or a file",
    ),
    (
        "file.write",
        "create",
        "refuse Conflict if the path exists when the call starts: write only a new file; one added there later refuses Conflict unless it holds the same bytes",
    ),
    ("file.blame", "line", "the first line blamed"),
    ("file.blame", "limit", "the most lines blamed"),
    (
        "file.edit",
        "old_string",
        "the text replaced; it must occur exactly once unless --replace-all",
    ),
    ("file.edit", "new_string", "the text that replaces it"),
    (
        "file.edit",
        "replace_all",
        "replace every occurrence instead of exactly one",
    ),
    (
        "file.rm",
        "recursive",
        "remove a folder with everything in it",
    ),
    (
        "file.mkdir",
        "mode",
        "permission bits of the folder, in octal, such as 0755",
    ),
    ("file.mv", "from", "the absolute path moved"),
    (
        "file.cp",
        "path",
        "the absolute path copied; a folder with everything in it",
    ),
    (
        "file.cp",
        "from",
        "copy the path as this Branch, main or Commit holds it, read at one Commit; this Branch when left out",
    ),
    ("file.write", "expected", FILE_EXPECTED),
    ("file.edit", "expected", FILE_EXPECTED),
    ("file.rm", "expected", FILE_EXPECTED),
    ("file.mkdir", "expected", FILE_EXPECTED),
    ("file.mv", "expected", FILE_EXPECTED),
    ("file.cp", "expected", FILE_EXPECTED),
    ("file.apply", "expected", FILE_EXPECTED),
    ("file.write", "unchanged_since", FILE_UNCHANGED_SINCE),
    ("file.edit", "unchanged_since", FILE_UNCHANGED_SINCE),
    ("file.rm", "unchanged_since", FILE_UNCHANGED_SINCE),
    ("file.mv", "unchanged_since", FILE_UNCHANGED_SINCE),
    ("file.cp", "unchanged_since", FILE_UNCHANGED_SINCE),
    ("file.apply", "unchanged_since", FILE_UNCHANGED_SINCE),
    (
        "file.cp",
        "overwrite",
        "replace what the destination holds instead of refusing Exists",
    ),
    ("sandbox.create", "name", "the new Sandbox's name"),
    (
        "sandbox.create",
        "machine",
        "the machine it runs on; this host's machine when left out",
    ),
    (
        "sandbox.create",
        "image",
        "the image it runs; the machine's own when left out",
    ),
    (
        "sandbox.create",
        "workspaces",
        "the Workspaces each of its daemons holds at most, 1 to 256; its machine's, else 16, when left out",
    ),
    (
        "sandbox.list",
        "project",
        "list only the Sandboxes running a daemon of this project's Store",
    ),
    (
        "sandbox.list",
        "machine",
        "list only this machine's Sandboxes",
    ),
    (
        "sandbox.remove",
        "force",
        "remove it while Workspaces are mounted or commands run; uncommitted changes are lost",
    ),
    (
        "sandbox.files",
        "path",
        "a folder or file of the Sandbox; its roots when left out",
    ),
    ("sandbox.log", "limit", "the most lines in one page"),
    (
        "workspace.list",
        "sandbox",
        "list only this Sandbox's Workspaces",
    ),
    (
        "workspace.list",
        "by",
        "list only Workspaces mounted by these callers: a caller, a prefix ending in _, or a comma list",
    ),
    ("workspace.mount", "project", "the project whose Branch it mounts"),
    ("workspace.mount", "branch", "a Branch other than main"),
    (
        "workspace.mount",
        "sandbox",
        "the Sandbox it mounts in; the project's Store daemon starts there if none runs",
    ),
    (
        "workspace.mount",
        "host",
        "mount on this host instead, with no Sandbox: handles host:<name>",
    ),
    (
        "workspace.mount",
        "path",
        "with --host: an empty folder of yours to mount at; <home>/sandbox/host/workspaces/<name> when left out",
    ),
    (
        "workspace.mount",
        "name",
        "the Workspace's name in its Sandbox; the Branch's name when left out",
    ),
    (
        "workspace.mount",
        "writeback",
        "cache writes in the kernel: a write returns before it reaches the Workspace; close, fsync, Commit, status and a normal unmount write it out first",
    ),
    (
        "workspace.mount",
        "allow_other",
        "with --host on Linux: let other identities enter the mount under its files' permissions, as Windows programs do through \\\\wsl.localhost on WSL2; needs the line user_allow_other in /etc/fuse.conf",
    ),
    (
        "workspace.mount",
        "force",
        "end the project's Store daemon there and close its Workspaces (uncommitted changes lost), then start another, when it is busy, was started with another address or login of its Store or, with --host, runs another build and serves Workspaces; without it such a mount is refused (Busy, or Unavailable for the address or login), naming them",
    ),
    (
        "workspace.exec",
        "cwd",
        "the folder it starts in, from the Workspace's root",
    ),
    (
        "workspace.exec",
        "env",
        "one environment variable, K=V; repeat for more",
    ),
    (
        "workspace.exec",
        "stdin",
        "pass this process's stdin to the command",
    ),
    (
        "workspace.cancel",
        "exec",
        "end only this command, by its exec id; every running one when left out",
    ),
    (
        "workspace.commit",
        "force",
        "commit over a head that moved since the mount instead of merging with it",
    ),
    (
        "workspace.unmount",
        "discard",
        "drop its uncommitted changes",
    ),
    (
        "workspace.unmount",
        "force",
        "cancel its running commands and abort its connection",
    ),
    (
        "workspace.status",
        "path",
        "list only changes under this folder",
    ),
    (
        "home.init",
        "adopt",
        "write layerfs.json for a home whose data is there but marker is missing; never moves or rewrites the data",
    ),
    (
        "home.log",
        "call",
        "only this call: a family (file) or family.call (file.write)",
    ),
    ("home.log", "project", "only calls on this project"),
    (
        "home.log",
        "client",
        "only calls from this front end: cli, node or rust",
    ),
    (
        "home.log",
        "tag",
        "only calls with this log tag, or a prefix ending in :",
    ),
    (
        "home.log",
        "outcome",
        "only calls with this outcome word or refusal code",
    ),
    (
        "home.log",
        "since",
        "only calls at or after this time, in milliseconds since 1970",
    ),
    (
        "home.log",
        "by",
        "only calls by these callers: a caller, a prefix ending in _, or a comma list",
    ),
    (
        "home.log",
        "workspace",
        "only calls that named this Workspace, by handle or 64-hex id",
    ),
    (
        "home.log",
        "store",
        "only calls that named this Store or one of its projects",
    ),
    (
        "home.log",
        "not_by",
        "leave out calls by these callers, matched as --by; repeatable",
    ),
    (
        "home.log",
        "not_tag",
        "leave out calls with this log tag, or a prefix ending in :; repeatable",
    ),
    ("home.log", "untagged", "only calls made with no log tag"),
    (
        "home.log",
        "writes",
        "only calls of the write class (made to change state), whatever their outcome",
    ),
    (
        "home.log",
        "limit",
        "the most lines in one page, 1 to 1000; a page past 1 MiB ends early",
    ),
    (
        "home.move",
        "to",
        "the new home folder, new or empty, on the same filesystem",
    ),
    (
        "machine.load_image",
        "image",
        "a Docker reference, image id or sha256: digest in the host's Docker",
    ),
    (
        "machine.prune",
        "image",
        "an image the machine holds; left off with --unused",
    ),
    (
        "machine.prune",
        "unused",
        "remove every image no Sandbox uses, except the machine's default",
    ),
    (
        "machine.files",
        "path",
        "a folder or file of the machine; its LayerFS folders when left out",
    ),
    ("machine.log", "limit", "the most lines in one page"),
    (
        "machine.stop",
        "force",
        "stop it and this home's Sandboxes on it without asking its worker; data stays",
    ),
    ("machine.create", "name", "the new machine's name"),
    ("machine.create", "disk", "the VM's data disk, such as 20G"),
    (
        "machine.create",
        "image",
        "the Sandbox image its Sandboxes run: a digest or a file",
    ),
    (
        "machine.create",
        "os_image",
        "the VM's OS image; the provider's own when left out",
    ),
    (
        "machine.update",
        "image",
        "the Sandbox image its Sandboxes run",
    ),
    (
        "machine.update",
        "docker",
        "the docker machine's Engine socket; \"\" chooses it again at the next start",
    ),
    ("machine.update", "wsl", "a Windows host's WSL distribution"),
    (
        "machine.update",
        "daemon",
        "the absolute path of the daemon a built-in machine's Sandboxes run",
    ),
    (
        "machine.update",
        "workspaces",
        "the Workspaces each daemon of a Sandbox on it holds at most, 1 to 256, when its create names none",
    ),
    (
        "store.list",
        "machine",
        "list only the sqlite Stores on this machine",
    ),
    ("store.create", "name", "the new Store's name"),
    (
        "store.create",
        "machine",
        "make it on this machine; the host machine when left out",
    ),
    (
        "store.connect",
        "url",
        "a postgresql:// address with no user or password",
    ),
    (
        "store.connect",
        "user",
        "the PostgreSQL role; needed on a Store's first connect",
    ),
    (
        "store.connect",
        "password",
        "the role's password, read from stdin; needed on a Store's first connect",
    ),
    (
        "store.connect",
        "dry_run",
        "check from this computer and each attached machine, and save nothing",
    ),
    (
        "store.attach",
        "machine",
        "the machine that may run the Store's Sandboxes",
    ),
    (
        "store.attach",
        "dry_run",
        "check from the machine as attach does, and record nothing",
    ),
    (
        "store.detach",
        "machine",
        "the machine that no longer runs the Store's Sandboxes",
    ),
    (
        "store.move",
        "machine",
        "the machine it moves to; the host machine moves it to this computer",
    ),
    (
        "store.doctor",
        "machine",
        "check a PostgreSQL Store from this attached machine only",
    ),
    (
        "store.repair_mount_holders",
        "action",
        "list, preview, settle, release, settle_legacy or audit",
    ),
    (
        "store.repair_mount_holders",
        "op",
        "the holder settle and release act on: 16 bytes of hex",
    ),
    (
        "store.repair_mount_holders",
        "legacy",
        "settle only a mount row without owner or place evidence",
    ),
    (
        "store.repair_mount_holders",
        "force",
        "settle a holder that still looks live",
    ),
    (
        "store.repair_mount_holders",
        "expect_dead",
        "settle or release only while the holder is still proven dead",
    ),
    (
        "store.repair_mount_holders",
        "operator",
        "the label a release records; empty is local",
    ),
    ("backup.connect", "name", "the bucket's name in this home"),
    (
        "backup.connect",
        "url",
        "bucket URL (http, https, r2, s3, gs or azblob) with an optional prefix",
    ),
    ("backup.connect", "access_key", "key ID, GCS token label or Azure account name"),
    (
        "backup.connect",
        "secret_key",
        "secret key or GCS bearer token, read from stdin",
    ),
    ("backup.list", "bucket", "list only this bucket"),
    ("backup.create", "store", "a sqlite Store"),
    (
        "backup.create",
        "file",
        "the file's name in the bucket; the Store's name when left out",
    ),
    (
        "backup.restore",
        "store",
        "the sqlite Store it becomes on this computer",
    ),
];

/// One example command line of each call.
const EXAMPLES: &[(&str, &str)] = &[
    ("home.init", "layerfs home init"),
    ("home.get", "layerfs home get --with platforms"),
    ("home.log", "layerfs home log --call file.write --limit 20"),
    ("home.clear_log", "layerfs home clear-log"),
    ("home.doctor", "layerfs home doctor"),
    ("home.move", "layerfs home move ~/.layerfs/home"),
    (
        "project.init",
        "layerfs project init shop/web ~/code/web --progress",
    ),
    ("project.list", "layerfs project list --store shop"),
    ("project.get", "layerfs project get shop/web"),
    (
        "project.stats",
        "layerfs project stats shop/web --branch work",
    ),
    (
        "project.export",
        "layerfs project export shop/web ~/out/web --branch work",
    ),
    ("project.delete", "layerfs project delete shop/old"),
    (
        "project.hide_path",
        "layerfs project hide-path shop/web /secrets.env",
    ),
    ("project.doctor", "layerfs project doctor shop/web"),
    ("project.verify", "layerfs project verify shop/web --progress"),
    (
        "branch.list",
        "layerfs branch list shop/web --prefix agent-",
    ),
    ("branch.get", "layerfs branch get shop/web work"),
    ("branch.fork", "layerfs branch fork shop/web work"),
    (
        "branch.merge",
        "layerfs branch merge shop/web work fix --into work-fixed",
    ),
    ("branch.publish", "layerfs branch publish shop/web work"),
    ("branch.remove", "layerfs branch remove shop/web work"),
    (
        "commit.list",
        "layerfs commit list shop/web work --limit 10",
    ),
    ("commit.get", "layerfs commit get shop/web 12df0720"),
    (
        "commit.diff",
        "layerfs commit diff shop/web work --with patch",
    ),
    (
        "file.read",
        "layerfs file read shop/web main /README.md --limit 20",
    ),
    ("file.stat", "layerfs file stat shop/web main /package.json"),
    ("file.list", "layerfs file list shop/web main /src"),
    (
        "file.glob",
        "layerfs file glob shop/web main '**/*.ts' /src",
    ),
    (
        "file.grep",
        "layerfs file grep shop/web main TODO /src --include '*.ts'",
    ),
    (
        "file.history",
        "layerfs file history shop/web work /src/app.ts",
    ),
    ("file.blame", "layerfs file blame shop/web work /src/app.ts"),
    (
        "file.write",
        "echo hi | layerfs file write shop/web work /hello.txt -m \"say hi\"",
    ),
    (
        "file.edit",
        "layerfs file edit shop/web work /app.ts --old-string foo --new-string bar",
    ),
    (
        "file.rm",
        "layerfs file rm shop/web work /build --recursive",
    ),
    ("file.mkdir", "layerfs file mkdir shop/web work /src/lib"),
    ("file.mv", "layerfs file mv shop/web work /old.ts /new.ts"),
    (
        "file.cp",
        "layerfs file cp shop/web work /template /src/page",
    ),
    (
        "file.apply",
        "git diff | layerfs file apply shop/web work --patch -m \"port 8080\"",
    ),
    (
        "sandbox.create",
        "layerfs sandbox create box",
    ),
    ("sandbox.list", "layerfs sandbox list --project shop/web"),
    ("sandbox.get", "layerfs sandbox get box --with stats"),
    ("sandbox.remove", "layerfs sandbox remove box"),
    ("sandbox.files", "layerfs sandbox files box"),
    ("sandbox.log", "layerfs sandbox log box --limit 50"),
    ("sandbox.tree", "layerfs sandbox tree box --full"),
    ("sandbox.doctor", "layerfs sandbox doctor box --full"),
    ("workspace.list", "layerfs workspace list --sandbox box"),
    (
        "workspace.mount",
        "layerfs workspace mount shop/web work --sandbox box",
    ),
    (
        "workspace.exec",
        "layerfs workspace exec box:work \"npm test\"",
    ),
    ("workspace.cancel", "layerfs workspace cancel box:work"),
    (
        "workspace.commit",
        "layerfs workspace commit box:work -m \"tests pass\"",
    ),
    ("workspace.unmount", "layerfs workspace unmount box:work"),
    ("workspace.status", "layerfs workspace status box:work"),
    (
        "workspace.changes",
        "layerfs workspace changes box:work --path /src",
    ),
    ("workspace.doctor", "layerfs workspace doctor box:work"),
    ("machine.list", "layerfs machine list --with live"),
    ("machine.get", "layerfs machine get docker --with live"),
    ("machine.images", "layerfs machine images docker"),
    (
        "machine.load_image",
        "layerfs machine load-image docker node:22-bookworm",
    ),
    ("machine.prune", "layerfs machine prune docker --unused"),
    ("machine.stats", "layerfs machine stats docker --with space"),
    ("machine.files", "layerfs machine files docker"),
    ("machine.log", "layerfs machine log docker --limit 50"),
    ("machine.start", "layerfs machine start docker --progress"),
    ("machine.stop", "layerfs machine stop docker"),
    (
        "machine.create",
        "layerfs machine create dev lima --cpus 4 --memory 8G",
    ),
    ("machine.remove", "layerfs machine remove dev"),
    ("machine.update", "layerfs machine update dev --cpus 8"),
    ("machine.tree", "layerfs machine tree docker"),
    ("machine.doctor", "layerfs machine doctor docker --full --fail-on error"),
    ("store.list", "layerfs store list --with stats"),
    ("store.get", "layerfs store get shop --with stats"),
    ("store.create", "layerfs store create shop"),
    (
        "store.connect",
        "layerfs store connect team postgresql://db.local:5432/team --user layerfs --password-stdin",
    ),
    ("store.disconnect", "layerfs store disconnect team"),
    ("store.attach", "layerfs store attach team --machine dev"),
    ("store.detach", "layerfs store detach team --machine dev"),
    ("store.move", "layerfs store move shop docker --progress"),
    ("store.remove", "layerfs store remove shop"),
    ("store.compact", "layerfs store compact shop --progress"),
    ("store.upgrade", "layerfs store upgrade shop --progress"),
    (
        "store.repair_mount_holders",
        "layerfs store repair-mount-holders shop/api main preview",
    ),
    ("store.tree", "layerfs store tree shop"),
    ("store.doctor", "layerfs store doctor shop"),
    ("store.verify", "layerfs store verify shop --progress"),
    (
        "backup.connect",
        "layerfs backup connect s3 s3://my-bucket --access-key KEY --key-stdin",
    ),
    ("backup.disconnect", "layerfs backup disconnect r2"),
    ("backup.list", "layerfs backup list"),
    ("backup.create", "layerfs backup create shop r2"),
    (
        "backup.restore",
        "layerfs backup restore r2 shop shop-restored",
    ),
    ("backup.doctor", "layerfs backup doctor r2"),
    ("backup.test_write", "layerfs backup test-write r2"),
];

/// One line on family `family`.
pub fn family(family: &str) -> Option<&'static str> {
    FAMILIES
        .iter()
        .find(|(name, _)| *name == family)
        .map(|(_, words)| *words)
}

/// What argument or option `name` of call `call` (`family.call`) means.
pub fn arg(call: &str, name: &str) -> Option<&'static str> {
    let of = |scope: &str| {
        ARGS.iter()
            .find(|(at, arg, _)| *at == scope && *arg == name)
            .map(|(_, _, words)| *words)
    };
    of(call).or_else(|| of("*"))
}

/// One example command line of call `call` (`family.call`).
pub fn example(call: &str) -> Option<&'static str> {
    EXAMPLES
        .iter()
        .find(|(name, _)| *name == call)
        .map(|(_, line)| *line)
}

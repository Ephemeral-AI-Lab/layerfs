# layerfs

The LayerFS SDK for Node: ten families — `home`, `project`, `branch`, `commit`,
`file`, `sandbox`, `workspace`, `machine`, `store`, `backup` — over one call
table of 92 calls into one native library. Each function makes one call; it
does not retry, replay or commit on its own. Results are plain objects with
snake_case keys, whole numbers are exact (`bigint` beyond
`Number.MAX_SAFE_INTEGER`), bytes are `Buffer`s, and the TypeScript typings
are generated from the call table.

## Install

Use Node 22 or later. This SDK is an ES module. TypeScript users need
`@types/node` 22 or later. For a release that provides the platform
packages, install with optional dependencies enabled.

```bash
npm install @layerfs/node --include=optional
```

## Platforms and addon loading

The SDK pins four optional packages to its own version. npm selects the
one matching the OS and architecture of the Node process.

| Node platform | x64 | arm64 |
| --- | --- | --- |
| macOS | `@layerfs/node-darwin-x64` | `@layerfs/node-darwin-arm64` |
| Linux with glibc | `@layerfs/node-linux-x64-gnu` | `@layerfs/node-linux-arm64-gnu` |

On Windows, install and run Node and the SDK inside WSL2. There is no
native Windows package. Linux requires glibc, including in WSL2. musl
distributions such as Alpine are unsupported. npm cannot check the minimum
glibc version required by a particular binary.

At import, the SDK selects one addon in this order.

1. If set, `LAYERFS_NATIVE` names the file to load. Relative paths start
   at the process working directory. An empty, missing or broken override
   stops the import.
2. A local `layerfs.node` beside `src/` takes precedence over npm packages.
   In a source checkout, run `npm --prefix api run build:native` from the
   repository root to create it.
3. Otherwise the SDK loads the matching package above. If it is missing,
   install it at the exact SDK version or reinstall with optional
   dependencies enabled.

A load failure names the selected file and reports the underlying error.
The loader never tries another binary after a failure.

## Example

```js
// demo.mjs
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { client, close } from "@layerfs/node";

const root = mkdtempSync(join(tmpdir(), "layerfs-"));
const folder = join(root, "app");
mkdirSync(folder);
writeFileSync(join(folder, "README.md"), "# app\n");

// the LayerFS root; its home is root/home
const lfs = client({ root });
try {
  await lfs.store.create("shop");
  await lfs.project.init("shop/app", folder);
  await lfs.branch.fork("shop/app", "agent", "main");
  await lfs.file.write("shop/app", "agent", "/notes.md", "# notes\n", { message: "add notes" });
  console.log((await lfs.file.read("shop/app", "agent", "/notes.md")).text.trim());
} finally {
  close();
  rmSync(root, { recursive: true, force: true });
}
```

Save it as `demo.mjs` and run `LAYERFS_CALLER=demo node demo.mjs`; it prints
`# notes`. Every call needs a caller, who makes it: `LAYERFS_CALLER`, or a
`caller` option on the call (`{ caller: "demo" }`); a call with neither is
refused `InvalidInput`. It uses a throwaway home and no machine or Sandbox.
The temporary directory must be on ext4, xfs or btrfs on Linux, or APFS or
HFS on macOS. Set `TMPDIR` to a directory on one of those filesystems if
necessary.

## Errors and uncertain outcomes

- A refused call throws `LayerFSError` with a stable `code` (one of fourteen
  public codes), a `message`, a `fix` (one shell line, or null) and the fields
  the next call needs as properties; check `code`, not the text. The
  library's structured `detail` is there only when the call passed
  `{ detail: true }`. Passing `{ signal }` (`AbortSignal`) asks a call to stop
  at its next checkpoint and throws `Stopped` with `detail: { phase, committed,
  where }` under `{ detail: true }` (`where` is the machine a sqlite Store
  lives on after stopping, or `null` when none applies).
- Every call is one attempt. There is no automatic retry, busy handler or
  replay, and a lost reply does not undo a mutation that was already
  published: read the state again. `Unknown`, and an error whose
  `attempted` is `true` (its request was sent and no answer settled it),
  mean the outcome is not known.
- Call `close()` before the process exits to release the Stores this process
  holds open; a later call opens them again.

## Docs

- [LayerFS 2.0 manual](https://github.com/Ephemeral-AI-Lab/layerfs/blob/716197c4999fb087aa0fb17bac5ceb48b0b556ae/docs/versioned/2.0.0/README.md)
- [The 61 calls](https://github.com/Ephemeral-AI-Lab/layerfs/blob/716197c4999fb087aa0fb17bac5ceb48b0b556ae/docs/versioned/2.0.0/calls.md)
- [Node and Python SDK](https://github.com/Ephemeral-AI-Lab/layerfs/blob/716197c4999fb087aa0fb17bac5ceb48b0b556ae/docs/versioned/2.0.0/sdk.md)
- [Limitations](https://github.com/Ephemeral-AI-Lab/layerfs/blob/716197c4999fb087aa0fb17bac5ceb48b0b556ae/docs/versioned/2.0.0/limitations.md)
- [The JavaScript package guide](https://github.com/Ephemeral-AI-Lab/layerfs/blob/716197c4999fb087aa0fb17bac5ceb48b0b556ae/api/README.md)
- [Source and issues](https://github.com/Ephemeral-AI-Lab/layerfs)

MIT licensed. The tarball ships `LICENSE`, `README.md`, `package.json`,
`src/*.js` and `src/index.d.ts`. The native package ships the addon separately.

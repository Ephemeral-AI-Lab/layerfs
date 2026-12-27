// Choose one addon before loading it. A broken override or local build is final.
import { AsyncResource } from "node:async_hooks";
import { statSync } from "node:fs";
import { createRequire } from "node:module";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const where = `${process.platform}/${process.arch}, Node ${process.version}`;
const build = "build it with `node api/scripts/native-addon.mjs` (or `npm --prefix api run build:native`) in the LayerFS repository, or point LAYERFS_NATIVE at a built addon";

function platformPackage() {
  const { platform, arch } = process;
  if (platform === "win32") throw new Error("On Windows, LayerFS runs inside WSL2. Install and run Node there.");
  if (!["darwin", "linux"].includes(platform) || !["x64", "arm64"].includes(arch)) {
    throw new Error(`No LayerFS native addon is available for ${where}`);
  }
  if (platform === "linux" && !process.report.getReport().header.glibcVersionRuntime) {
    throw new Error(`The LayerFS Linux addon requires glibc. musl is unsupported (${where}).`);
  }
  return `@layerfs/node-${platform}-${arch}${platform === "linux" ? "-gnu" : ""}`;
}

function addonPath() {
  const explicit = process.env.LAYERFS_NATIVE;
  if (explicit !== undefined) {
    if (!explicit || !statSync(explicit, { throwIfNoEntry: false })?.isFile()) {
      throw new Error(`the LayerFS native addon is missing: ${explicit} (named by LAYERFS_NATIVE on ${where}). ${build}`);
    }
    return resolve(explicit);
  }
  const local = fileURLToPath(new URL("../layerfs.node", import.meta.url));
  if (statSync(local, { throwIfNoEntry: false })) return local;

  const name = platformPackage();
  try {
    return require.resolve(name);
  } catch (cause) {
    if (cause.code !== "MODULE_NOT_FOUND") throw cause;
    throw new Error(`the LayerFS native addon is missing: ${local} (${where}). Install ${name} at the same version as @layerfs/node, or ${build}`, { cause });
  }
}

function loadAddon(path) {
  try {
    return require(path);
  } catch (cause) {
    throw new Error(`the LayerFS native addon at ${path} could not be loaded on ${where}: ${cause.message}. ${build}`, { cause });
  }
}

export const native = loadAddon(addonPath());

const pending = new Map();
let nextId = 0n;
const calls = new native.Calls((messages) => {
  // Native queues a call's answer after its last event on this same handle.
  for (const { id, event, text } of messages) {
    const call = pending.get(id);
    if (event) {
      try {
        call.onEvent(text);
      } catch (error) {
        // Report an unexpected delivery failure after draining this batch.
        queueMicrotask(() => { throw error; });
      }
    } else {
      finished(id);
      call.resolve(text);
    }
  }
});

function finished(id) {
  pending.delete(id);
  if (pending.size === 0) calls.active(false);
}

/** Runs one call and resolves to its JSON answer after dispatching its events. */
export function callNative(name, args, root, scope, onEvent, cancellation) {
  return new Promise((resolve, reject) => {
    const id = String(nextId++);
    const handler = onEvent && AsyncResource.bind(onEvent, "LayerFSCallEvent");
    if (pending.size === 0) calls.active(true);
    pending.set(id, { onEvent: handler, resolve });
    try {
      const request = { id, name, args, root, scope, events: onEvent !== undefined };
      const refused = calls.start(request, cancellation);
      if (refused != null) {
        finished(id);
        resolve(refused);
      }
    } catch (error) {
      finished(id);
      reject(error);
    }
  });
}

// The native addon: the `layerfs.node` beside the package's `src`, or the
// file `LAYERFS_NATIVE` names. Nothing else is tried: a missing addon is an
// error, never a different build found elsewhere. `node api/scripts/native-addon.mjs`
// builds the package's own.
import { AsyncResource } from "node:async_hooks";
import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";

const require = createRequire(import.meta.url);
const explicit = process.env.LAYERFS_NATIVE;
const path = explicit ? explicit : fileURLToPath(new URL("../layerfs.node", import.meta.url));
const where = `${process.platform}/${process.arch}, Node ${process.version}`;
const build = "build it with `node api/scripts/native-addon.mjs` (or `npm --prefix api run build:native`) in the LayerFS repository, or point LAYERFS_NATIVE at a built addon";

if (!existsSync(path)) {
  throw new Error(`the LayerFS native addon is missing: ${path} (${explicit ? "named by LAYERFS_NATIVE" : "the package's own"}; this is ${where}); ${build}`);
}

export let native;
try {
  native = require(path);
} catch (cause) {
  throw new Error(`the LayerFS native addon at ${path} could not be loaded on ${where}: ${cause.message}; ${build}`, { cause });
}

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

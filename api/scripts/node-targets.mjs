// The build and the packager agree on one filename per Cargo target.
export const targets = [
  { triple: "aarch64-apple-darwin", os: "darwin", cpu: "arm64" },
  { triple: "x86_64-apple-darwin", os: "darwin", cpu: "x64" },
  { triple: "x86_64-unknown-linux-gnu", os: "linux", cpu: "x64", libc: "glibc" },
  { triple: "aarch64-unknown-linux-gnu", os: "linux", cpu: "arm64", libc: "glibc" },
].map((target) => {
  const platform = `${target.os}-${target.cpu}${target.libc ? "-gnu" : ""}`;
  return { ...target, name: `@layerfs/node-${platform}`, file: `layerfs.${platform}.node` };
});

export function targetFor(triple) {
  const target = targets.find((entry) => entry.triple === triple);
  if (!target) throw new Error(`Unsupported Node addon target: ${triple}`);
  return target;
}

# Every week

Also before a release. Run every script in `perf/`, and the larger private
suites, on one machine against three builds:

```text
last release   |   last week's main   |   this week's main
```

- **Compare with the last release too.** It catches ten small slowdowns
  that each passed on their own.
- **Two builds at a time:** each script takes two. That is one run against last
  week and one against the last release. Do not keep the `result.json` it
  overwrites.
- **FUSE and `none` cases** run on Linux with Docker, NFS cases on a Mac.
- **Over a [limit](../../maintain-layerfs/costs.md#limits):** open a public
  `{perf}` issue with the case and the numbers. Rerun that one case on the
  commits in between to find the cause.
- **Priority:** P1 on a common path, fixed before the next release;
  otherwise P2. It does not stop daily merges.
- **When the weekly run passes an hour,** remove the oldest cases that
  never found anything. Git still has them.

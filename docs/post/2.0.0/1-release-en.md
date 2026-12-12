# Post 1 (English): LayerFS 2.0 release

> **Status:** Release candidate for LayerFS 2.0.0. Draft X post, not yet posted.

The release post. Attach the 2.0 release film
(`layerfs-website/public/video/layerfs-v2.0.0-release.mp4`); the text follows the
film's order and carries no measured numbers. [Chinese](1-release-zh.md).

```text
🚀 LayerFS 2.0 is here.

In 1.0 we shared six ideas for agent filesystems. Some were only promises. 2.0 makes them real. ✨

🌐 Decentralized agents, for real: with a PostgreSQL Store, agents on different computers work in one project and share one history. Every tool call from every agent becomes a Commit, and agents on the same Branch see each other's Commits at once. ⚔️ Conflicts are caught at tool-call time, right at Commit, and a last-writer-wins rule (.lww) covers the files that should never conflict.

💻 Run anywhere: 1.0 had only Docker 🐳. 2.0 adds Apple container 🍎 and Lima VMs, and runs Workspaces natively on macOS and Linux 🐧, with no VM at all. Same mount → run → commit → unmount, everywhere.

🛟 Durable and lean: SQLite Stores back up to MinIO or Cloudflare R2 ☁️, so a lost laptop is just a restore. And 2.0 compacts 🗜️: it keeps all live history and reclaims the bytes no Branch can reach.

⚡ Ephemeral Workspaces. 📚 Durable shared history. Open source, MIT. 🧪 This is a pre-release; install it by handing your coding agent one prompt 🤖: github.com/Ephemeral-AI-Lab/layerfs
```

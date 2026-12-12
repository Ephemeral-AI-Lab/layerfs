# Post 1 (Chinese): LayerFS 2.0 release

> **Status:** Release candidate for LayerFS 2.0.0. Draft X post, not yet posted.

[Post 1](1-release-en.md) in Chinese. LayerFS's own terms (Store, Branch,
Commit, Workspace, Sandbox) stay in English, as the commands and docs name them.

```text
🚀 LayerFS 2.0 来了。

在 1.0 里，我们分享了六个关于智能体文件系统的想法，其中一些还只是承诺。2.0 把它们变成了现实。✨

🌐 真正的去中心化智能体：借助 PostgreSQL Store，不同电脑上的智能体可以在同一个项目里工作，共享同一份历史。每个智能体的每一次工具调用都会成为一个 Commit，同一个 Branch 上的智能体能立刻看到彼此的 Commit。⚔️ 冲突在工具调用时、也就是 Commit 的那一刻就会被发现；对于那些永远不该冲突的文件，last-writer-wins 规则（.lww）让最新的修改生效。

💻 随处运行：1.0 只支持 Docker 🐳。2.0 新增了 Apple container 🍎 和 Lima 虚拟机，还能在 macOS 和 Linux 🐧 上原生运行 Workspace，完全不需要虚拟机。同样的 mount → run → commit → unmount，到哪里都一样。

🛟 可靠又精简：SQLite Store 可以备份到 MinIO 或 Cloudflare R2 ☁️，电脑丢了，恢复一下就好。2.0 还会压缩存储 🗜️：保留全部有效历史，回收任何 Branch 都用不到的空间。

⚡ 短暂的 Workspace，📚 持久共享的历史。开源，MIT 许可。🧪 这是预发布版本；把一句提示交给你的编程智能体就能安装 🤖：github.com/Ephemeral-AI-Lab/layerfs
```

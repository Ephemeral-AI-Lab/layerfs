# Post 2 (Chinese): LayerFS in LayerFS

> **Status:** Release candidate for LayerFS 2.0.0. Draft X post, not yet posted.

[Post 2](2-layerfs-in-layerfs-en.md) in Chinese. The numbers and their sources
are in the English file; LayerFS's own terms (Store, Branch, Commit, Workspace,
Sandbox) stay in English.

```text
我们在 LayerFS 里开发了 LayerFS

这是我们过去一周尝试着在LayerFS里面开发LayerFS：github.com/Ephemeral-AI-Lab/layerfs

为什么要这样做

LayerFS 是为编程智能体设计的文件系统：每个智能体都有自己的 Workspace，一份完整的项目副本，创建几乎不花成本；它做的每一次修改都可以保存为一个 Commit。检验它最好的办法，就是自己用。所以过去一周，开发 LayerFS 的智能体把所有工作都放在了 LayerFS 里面。

我们怎么工作

没有用 git worktree。每个智能体从 main 分出自己的 Branch，通过 LayerFS 读写文件，在 Sandbox 里编译和测试。每一步都保存为一个 Commit，改完的工作再发布回 main。所有 Branch，不管做完没做完，都作为工作记录保留了下来。

两个 Store：源码和构建

我们用了两个 Store，是同一台服务器上的两个数据库。

源码 Store 存代码。智能体从 main 分出 Branch，每次修改和测试都落成一个 Commit，改完的工作再发布回 main。

构建 Store 存 Cargo 的编译产物。LayerFS 的测试构建是一个 30 到 60 GB 的 target 目录，这正是 Rust 项目用 worktree 代价那么大的原因。每个智能体在源码旁边挂载一个已经编译好的 target，在里面编译，再把它提交成 Commit，这样下一个任务直接从编译好的状态开始，而不是从零开始。

分开存放有两个好处。源码历史保持小巧，每晚备份；编译产物随时可以重新生成，可以按自己的节奏压缩或丢弃，不会影响代码的历史。

数字：从 12 月 2 日到现在

源码：375 个 Branch 上的 4,802 个 Commit。这些 Commit 加起来是 1,005 GB 的文件树，LayerFS 只新存了 852 MB，小了 1,209 倍。

构建：15 个构建 Branch 上的 46 个 Commit。2,039 GB 的构建文件树，只存了 91 GB，小了 22 倍。

一次构建要多少空间：
- 从已编译好的基础上分出一个新 Branch 做第一次构建，新增 5 到 7 GB。
- 改动很小之后重新构建，只新增 58 到 88 MB。
- 改动深入到 Store 服务内部，新增 629 MB。

加起来，大约 3 TB 的文件树，没有做过任何压缩，每个 Branch 都保留着：源码 Store 占 2.7 GB，构建 Store 占 97 GB。这大约只相当于三四个带着自己 LayerFS 编译产物的 worktree 占的磁盘，而它们只能保留最新的状态。

我们还搭建了自己的基准测试体系

这里展示一部分结果，让你对 LayerFS 的存储效率有个直观的感受。Store 保留每一个版本，而且在全部 16 个存储用例里，都比逐个保存完整文件更小：最好只占完整副本的 3.3%，最差也只占 58%。

- 10 个项目的 node_modules：166 MB，而不是 4.98 GB，小了 30.1 倍。
- 重复文件：381 MB，而不是 6.03 GB，只占完整副本的 6.3%。
- 以增量保存的小改动：114 MB，而不是 1.08 GB，占 11%。
- 不断增长的历史：35.1 MB，而不是 207 MB，占 17%。
- 压缩整理之后：20.0 MB，而不是 136 MB，占 15%。
- 仅靠压缩：228 MB，而不是 453 MB，占 50%。

LayerFS 2.0 预发布版本（main 分支 c85cef5569，release 构建），SQLite Store。全部结果：layerfs.ai/benchmarks

试一试

LayerFS 2.0 是预发布版本，开源，MIT 许可。把一句提示交给你的编程智能体就能安装：github.com/Ephemeral-AI-Lab/layerfs
```

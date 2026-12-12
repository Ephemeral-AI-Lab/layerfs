# Post 4 (Chinese): Quarry v4

> **Status:** Release candidate for LayerFS 2.0.0. Draft X post, not yet posted.

[Post 4](4-quarry-v4-en.md) in Chinese. The numbers are the
[Quarry v4 record](../../use_case/quarry_v4/README.md)'s; LayerFS's own terms
(Store, Branch, Commit, Workspace, Sandbox) stay in English.

```text
这是我们为展示 LayerFS 做的一个使用案例：十一个智能体，一个 Store，三个小时，一个 SQL 引擎。

LayerFS 已开源（github.com/Ephemeral-AI-Lab/layerfs）。在 Quarry v4 里，一个 Claude 主导智能体和十个 Claude 子智能体，用 2 小时 56 分钟给 Strata（一个用 Rust 写的、兼容 SQLite 的 SQL 引擎）加上了 WAL、触发器、外键、窗口函数、JSON、基于代价的查询规划器、外部排序和兼容 sqlite3 的命令行。没有用 git worktree：每个智能体都只通过 layerfs 调用工作。

协作：主导智能体定下目标，九个工作智能体各领一个功能，分出自己的 Branch，自己发布到 main，经常同时改同一批 crate。成功发布 30 次；另有 6 次被拒绝，因为在那之前 main 已经被别人更新了：冲突在发布那一刻就被发现，没有任何工作被覆盖。

Sandbox：十一个智能体共用一个 Docker Sandbox，最多同时有九个 cargo 构建在里面跑。运行期间，我们两次在它们工作时更换了 LayerFS 的运行版本：所有挂载都关闭了，每个智能体重新挂载，已经提交的工作一点都没丢。

Workspace：每个构建都在自己的 Workspace 里跑，一棵完整的工作目录树，挂载时不复制任何东西。挂载源码树中位数 13 毫秒，挂载最大 1.25 GB 的构建树 11 毫秒；除了执行命令以外的所有调用，中位数 10 毫秒。

存储，这是我们最自豪的部分：每个 Branch、每个 Commit 都保留着。197 个 Branch 上的 1,901 个 Commit，大多带着完整的 cargo target 目录，加起来是 79.3 GB 的文件树，而 Store 文件只有 4.78 GB，小了 16.6 倍。
- 1,117 个源码 Commit 只新存了 2.4 MB：每个 Commit 大约 2 KB。
- 保留下来的 73 次构建，41.7 GB 的构建文件树，只存了 3.96 GB。
- 分出一个带着 0.81 GB 构建产物的 Branch，新增 0 字节。

完整记录：github.com/Ephemeral-AI-Lab/layerfs/tree/main/docs/use_case/quarry_v4
```

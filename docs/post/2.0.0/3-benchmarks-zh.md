# Post 3 (Chinese): the LayerFS 2.0 benchmarks

> **Status:** Release candidate for LayerFS 2.0.0. Draft X post, not yet posted.

[Post 3](3-benchmarks-en.md) in Chinese. The numbers and their sources are in
the English file; LayerFS's own terms (Store, Branch, Commit, Workspace) stay in
English.

**Images.** Attach these four, in this order, to the first post of the thread:
[overview](assets/3-benchmarks-1-overview-zh.png),
[storage](assets/3-benchmarks-2-storage-zh.png),
[big-file edits](assets/3-benchmarks-3-big-file-edits-zh.png),
[small files](assets/3-benchmarks-4-small-files-zh.png).

```text
我们还搭建了自己的基准测试体系

这里展示 LayerFS（github.com/Ephemeral-AI-Lab/layerfs）的一部分结果，让你对它的存储效率，以及它处理智能体日常修改的速度，有个直观的感受。下面每个耗时都是完整的一轮：挂载 Workspace、执行命令、把改动提交成 Commit、卸载。

存储：保留每一个版本，而且总是比逐个保存完整文件更小。在全部 16 个存储用例里，Store 最好只占完整副本的 3.3%，最差也只占 58%。
- 10 个项目的 node_modules：166 MB，而不是 4.98 GB，小了 30.1 倍。
- 重复文件：381 MB，而不是 6.03 GB，只占完整副本的 6.3%。
- 以增量保存的小改动：114 MB，而不是 1.08 GB，占 11%。
- 不断增长的历史：35.1 MB，而不是 207 MB，占 17%。
- 压缩整理之后：20.0 MB，而不是 136 MB，占 15%。
- 仅靠压缩：228 MB，而不是 453 MB，占 50%。

大文件上的小改动：代价取决于改了多少，而不是文件有多大。在 100 MiB 的文件里改 4 KiB，和在 1 MiB 的文件里改差不多快。
- 在 100 MiB 文件中间覆盖 4 KiB：整轮 70.4 毫秒，其中 Commit 11.0 毫秒。
- 在 100 MiB 文件末尾追加 4 KiB：67.1 毫秒，Commit 8.8 毫秒。
- 把 100 MiB 文件末尾截掉 4 KiB：73.5 毫秒，Commit 8.6 毫秒。

小文件：Commit 的代价取决于改了什么，而不是项目里有多少文件。
- 在 1,000 个文件的目录树里改 10 个文件：56.8 毫秒；在 100,000 个文件的目录树里：70.5 毫秒，Commit 21.1 毫秒。文件多了 100 倍，时间只多了 0.2 倍。
- 重命名一个有 10,000 个文件的目录：整轮 60.6 毫秒，重命名本身 10.5 毫秒，Commit 9.6 毫秒。
- smallfile 每秒创建 6,785 个 4 KiB 小文件，每秒读取 8,740 个；把它创建的文件全部提交只要 48.2 毫秒。
- mdtest 每秒创建 4,490 个空文件，每秒删除 7,718 个。

大量 Branch：Store 里有 1,000 个 Branch 时，挂载一个 Workspace 只要 51.1 毫秒；Branch 多了 1,000 倍，挂载时间最多只增加到 1.6 倍。

大块读写：fio 以 1 MiB 块写入，速度 421 MiB/s；4 KiB 随机读达到 16,000 IOPS。

LayerFS 2.0 预发布版本（main 分支 c85cef5569，release 构建），SQLite Store，每个用例测一次。全部结果：layerfs.ai/benchmarks
```

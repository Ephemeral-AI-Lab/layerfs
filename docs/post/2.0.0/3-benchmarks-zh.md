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
AI 智能体一旦开始高频试错、多分支并行干活，最常见的三个痛点就是：硬盘瞬间被塞爆、项目一大就卡顿、改个小东西要等半天。

我们跑了一套实测，看看 LayerFS（github.com/Ephemeral-AI-Lab/layerfs）把这些体验优化到了什么程度。下面每个耗时都是完整走完一轮的时间：打开工作区 → 执行命令 → 保存修改 → 关闭工作区。

1）AI 频繁试错，硬盘很快被撑爆？
哪怕保留每一个历史版本，占用的空间也远小于直接复制文件。在全部 16 项存储测试里，最好只占完整副本的 3.3%，最差也只占 58%。
- 10 个项目的依赖包（node_modules）：4.98 GB → 166 MB，不到原来的 1/30（省 96% 以上）
- 大量重复文件：6.03 GB → 381 MB，只占 6.3%
- 持续小改动：1.08 GB → 114 MB，占 11%
- 不断变长的历史版本：207 MB → 35.1 MB，占 17%
- 整理压缩后：136 MB → 20.0 MB，占 15%
- 完全没有重复内容、纯靠压缩：453 MB → 228 MB，只占一半

2）大文件只改几个字，也要重新等半天？
以前改大文件往往要整份重写；现在花多少时间只看改了多少，不看文件原本有多大。在 100 MiB 的大文件里改 4 KiB，和在 1 MiB 的文件里改差不多快。
- 中间覆盖 4 KiB：整轮 70.4 毫秒（保存 11.0 毫秒）
- 末尾追加 4 KiB：整轮 67.1 毫秒（保存 8.8 毫秒）
- 末尾截掉 4 KiB：整轮 73.5 毫秒（保存 8.6 毫秒）

3）项目文件一多，保存和改名就卡顿？
保存耗时只取决于改了几个文件，不会因为项目越来越大而变慢。
- 同样改 10 个文件：1,000 个文件的项目 56.8 毫秒；100,000 个文件的项目 70.5 毫秒（保存 21.1 毫秒）。项目大了 100 倍，只多花 13.7 毫秒
- 给装 10,000 个文件的文件夹改名：整轮 60.6 毫秒（改名 10.5 毫秒，保存 9.6 毫秒）
- 高频批量小文件（smallfile）：每秒建 6,785 个 4 KiB 文件、读 8,740 个，全部保存只要 48.2 毫秒
- 大量空文件操作（mdtest）：每秒创建 4,490 个，每秒删除 7,718 个

分支开太多，环境会不会越开越慢？
即使 Store 里已经同时存了 1,000 个 Branch，新打开一个工作区也只要 51.1 毫秒。分支数量翻了 1,000 倍，打开时间最多只增加到 1.6 倍，依然是毫秒级秒开。

基础读写会不会拖后腿？
fio 测试里，大块连续写入（1 MiB 块）421 MiB/s，小块随机读取（4 KiB）16,000 IOPS，日常操作流畅不卡顿。

LayerFS 2.0（main 分支 c85cef5569，release 构建），SQLite Store，每个用例测一次。全部结果：layerfs.ai/benchmarks
```

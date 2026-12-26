# ovnfs 怎样实现隔离工作目录

> **Status:** Research. 源码调研，仅供设计参考。对照实验运行在本机的 LayerFS 和 NTFS 上，未安装或运行 ovnfs。

调研固定在 [stencil-hq/ovnfs 的 c7f780a](https://github.com/stencil-hq/ovnfs/tree/c7f780a1934a385210e349bb2c0a0d07d11c9489)，项目使用 Go，采用 [MIT 许可](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/LICENSE)。
本文用一次改文件的过程说明它的工作原理，最后列出对 [LayerFS Windows 路线](../architecture/engine/kernel-routes/winfsp.md) 的影响。

## 从打开目录到合回修改

```text
CLI / 嵌入式调用 ── 管理协议 ── Registry ── 创建、快照、分叉、合并
                                  │
应用读写 ── WinFsp / SMB / FUSE / NFS ── Export 路由 ── checkout
                                                       ├─ 当前可写层
                                                       ├─ 冻结层，按新到旧查找
                                                       └─ 基线与分类后的本机文件
```

1. [创建 checkout](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/checkout/operations.go#L66) 时先[捕获源目录](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/base/base.go#L165)。
   可以直接处理普通目录。Git 项目有独立的 Git 目录，多个 checkout 可以复用同一份基线。
   `capture.idx` 保存路径、类型、元数据和内容标识，按只读方式映射。首次捕获仍需处理目录，
   后续可以利用 stat 缓存和相同基线，不能由此推断所有 `new` 都是常数时间。
2. 一个守护进程的挂载根下面有多个 checkout。应用打开 `O:\alpha\src\a.cpp` 时，
   [路由器](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/export/router.go#L136) 选中 alpha，
   [Overlay.OpenFile](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/overlay/overlay.go#L718) 将读请求交给命中层。
   上层没有文件时才继续查找下层。删除通过白化标记遮住旧名字，目录重命名可以用
   [重定向标记](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/internals.md#L162-L170) 保留下层位置。
3. 第一次改写下层文件时，[copyUp](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/overlay/overlay.go#L2094) 把内容带到当前 checkout 的可写层。
   临时对象先准备好再发布。小文件可先放内存，之后写入磁盘。这里可能复制整个文件，
   后续对象存储的分块去重并不会把每次首次修改都变成按块复制。
4. [snap](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/checkout/operations.go#L1077-L1115) 先协调正在使用的后端，保存 Git 状态，
   [取得该 checkout 的冻结锁](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/checkout/operations.go#L1343-L1430)，排空内存改动。
   非空 upper 被移动为冻结层，[Freeze](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/overlay/overlay.go#L267-L327) 转交索引。
   分叉可以复用基线和冻结层，后续写入自己的新 upper。后台按变更路径构造树，并写入内容仓库。
5. [apply](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/checkout/diff.go#L518-L577) 比较共同基线、checkout 当前内容及原目录现状。
   可合并的文本做三方合并，冲突按类型处理。对同一源目录的合并会串行执行，并记录已经合回的版本。
   [land](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/checkouts.md#landing-commits-land) 则处理 Git 提交。
   这些操作和 LayerFS 在 Store 中发布 Branch 头有不同的语义。

## 哪些文件真正隔离

[分类规则](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/configuration.md) 决定每条路径怎样处理。下表的例子以实际命中的规则为准。

| 类别 | 在 checkout 里的行为 | 对协作的影响 |
| --- | --- | --- |
| source | 捕获并按需复制到可写层 | 参与源文件差异、合并和远端内容传输 |
| cache | 可读取符合创建时状态的本机缓存，宿主重写后旧入口会失效 | 避免复制依赖和构建产物，不能当作完整的历史快照 |
| local | 创建时为该 checkout 单独复制 | 可供本地工具使用，修改不自动回写原目录 |
| hidden | 从视图排除 | 需要核对规则才能解释缺失路径 |

[远端 attach](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/remote.md#attach) 先传树和元数据，远端核对树标识。
列目录不需要取回文件正文，第一次打开才按内容标识取回并缓存，还会批量预取附近的小文件。
隔离范围是文件视图，执行不可信代码仍需要进程和权限隔离。LayerFS 当前要求保留完整工作区，
直接照搬分类过滤会改变 .git、依赖及构建输出的语义。

## Windows 前端有哪些关键选择

- [前端选择](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/serve.go#L552-L564) 取决于系统。
  Linux 默认 FUSE，macOS 默认 NFS。Windows 在 SMB 客户端只能访问 445 且 WinFsp 可用时默认选 WinFsp，其他情况默认 SMB。
  这两条路径独立。使用 [WinFsp 网络卷](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/winfsp/mount_windows.go#L25-L56)
  不会启动 SMB 服务器。它通过 go-winfsp 注册回调，保留名称大小写且按大小写区分，并向工具报告 NTFS 名称。
  这是卷的呈现方式，不能据此断言它具备 NTFS 全部功能。
- [句柄表](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/winfsp/fs_windows.go#L25-L73) 用互斥锁管理，单个句柄持有文件对象、稳定节点 ID 和读写锁。
  [文件身份](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/internals.md#file-identity) 跟随 copy-up、落盘、冻结和改名。
  首次可写打开后，[reopenReaders](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/winfsp/fs_windows.go#L276-L326)
  按节点 ID 将之前打开的读句柄切到当前副本，避免继续读到旧内容。
  LayerFS 已经以 VFS inode 持有引用，适合借鉴测试条件，无须复制整套句柄重开流程。
- [文件和目录元数据缓存](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/winfsp/winfsp.go#L12-L15) 有一秒有效期。
  绕开挂载路径的变更可能不能触发目录通知，见[已知限制](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/limitations.md#L68-L74)。
  LayerFS 目前保留零超时。是否放宽缓存应由一致性测试决定。
- [安全描述符](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/winfsp/fs_windows.go#L48-L72) 统一授予守护进程用户和 SYSTEM 完全控制。
  映射属于登录会话。LayerFS 已有按 inode 保存的 DACL 和继承测试，不能用统一描述符替代。
- [符号链接](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/winfsp/fs_windows.go#L651-L728) 通过 reparse point 编解码，也处理目录联接输入。
  [SMB 创建硬链接](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/smb/setinfo.go#L273-L346) 使用文件系统 Link 操作，替换已存在名字时先建同目录临时链接再改名。
  [SMB 端到端测试](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/smb/e2e_test.go#L510-L545) 覆盖了冲突和替换。
  这里没有绕过 [WinFsp 2.2 驱动对 FileLinkInformation 的拒绝](https://github.com/winfsp/winfsp/blob/v2.2/src/sys/fileinfo.c#L1885-L1886)。

## 崩溃后能恢复什么

[管理状态](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/internals.md#persistence) 记录在版本化的 state.json 中。
创建、冻结和移除等跨步骤操作可写入意图，启动时 [recoverIntents](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/checkout/persist.go#L344)
根据已发布状态处理未完成的步骤。日常文件写入不逐次更新这份管理状态。

[内存层](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/internals.md#memory-tiers) 默认共享 64 MiB 预算，
小文件可在空闲约两秒、资源压力或显式快照等情况下写到 upper。
[WinFsp Flush](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/winfsp/fs_windows.go#L451-L467) 会尝试调用文件提供的 Sync，
而[内存文件的 Sync](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/overlay/memory.go#L1246-L1271) 是否实际写盘取决于配置和文件状态。
[作者列出的持久性边界](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/docs/internals.md#L256-L263) 包括未封存对象包可能丢失，
等待快照树计算完成也不能保证断电后所有字节仍在。管理操作的恢复记录不能替代数据持久化。

## 对 LayerFS 的实际验证

参考 [ovnfs 的打开文件测试](https://github.com/stencil-hq/ovnfs/blob/c7f780a1934a385210e349bb2c0a0d07d11c9489/winfsp/winfsp_windows_test.go#L444-L497)，在本机分别调用 NTFS 和 LayerFS。
使用自行编写的 [Win32 请求](../../engine/crates/layerfs-winfsp/tests/NameChange.cs) 和
[生产场景回归](../../engine/crates/layerfs-winfsp/tests/production.ps1)，没有引入 ovnfs 依赖。

| 场景 | 实测结论 |
| --- | --- |
| 显式 POSIX 删除、替换仍有打开句柄的文件 | 启用 SupportsPosixUnlinkRename 前两个请求都返回 87，启用后与 NTFS 一样返回 0。旧句柄写入不污染新名字。 |
| 只改大小写、映射文件重命名 | 原版本会返回名称冲突、保留旧拼写或长期忙。新版本在释放写视图后首次 Commit 成功，重挂载校验通过。 |
| 多进程协作 | 四个独立进程验证字节锁冲突、交错写入和替换，提交后重新挂载核对 SHA-256。 |
| 尚未覆盖完整语义的部分 | 本地探测设置 Hidden 和 Archive 后读回 Normal。原生硬链接仍被驱动拒绝。故障恢复仍以 [客机实验](../../engine/crates/layerfs-winfsp/guest-results.md) 的范围为准。 |

建议保留当前按 inode 的权限模型和显式 Commit。若原生硬链接是刚需，可独立评估 SMB 客户端
与服务端对链接创建、枚举、共享锁和权限的端到端支持。不能从协议处理函数推断所有 Windows 应用都可兼容。

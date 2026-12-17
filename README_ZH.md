# fog-drive

> 一个自托管的通用网盘引擎：**元数据与数据分离**、**单实例可挂载多个对象存储**、Rust 内核 + Tauri 桌面端。

[![status](https://img.shields.io/badge/status-design--phase-orange)]()
[![rust](https://img.shields.io/badge/rust-2024%20edition-dea584)](https://www.rust-lang.org/)
[![tauri](https://img.shields.io/badge/ui-tauri%202-24c8db)](https://tauri.app/)
[![license](https://img.shields.io/badge/license-AGPL--3.0-blue)](./LICENSE)

[English](./README.md) | **简体中文**

---

## 目录

- [这个项目是什么](#这个项目是什么)
- [设计目标与非目标](#设计目标与非目标)
- [架构总览](#架构总览)
- [存储模型：文件 → Chunk → Slice → Block](#存储模型文件--chunk--slice--block)
- [元数据层（SlateDB）](#元数据层slatedb)
- [多对象存储与存储池](#多对象存储与存储池)
- [读写路径与崩溃一致性](#读写路径与崩溃一致性)
- [性能设计](#性能设计)
- [加密与压缩](#加密与压缩)
- [网盘特性](#网盘特性)
- [对外接口与客户端](#对外接口与客户端)
- [工作区结构](#工作区结构)
- [配置示例](#配置示例)
- [与同类系统对比](#与同类系统对比)
- [关键技术决策与取舍](#关键技术决策与取舍)
- [内部工作记录](#内部工作记录)
- [路线图](#路线图)
- [开发](#开发)
- [License](#license)

---

## 这个项目是什么

`fog-drive` 是一套**可自托管的网盘后端 + 客户端**。它不直接管理物理磁盘，而是把「对象存储」当作磁盘用：

- **数据面**：文件被切成块，压缩加密后存进一个或多个 S3 兼容对象存储（AWS S3、Cloudflare R2、阿里云 OSS、MinIO、RustFS、本地目录……）。
- **元数据面**：文件树、inode、权限、块指针、引用计数存放在 [SlateDB](https://slatedb.io/)（对象存储上的 LSM 树）里。
- **用户面**：Rust 服务端提供 HTTP / WebDAV / gRPC，Tauri 桌面端和 Web UI 提供类网盘的操作体验。

核心差异化在于第 5 节提到的[**多对象存储池**](#多对象存储与存储池)：一个实例可以同时接多家、多个 bucket 的数据卷，新数据自动落到容量充足的卷上，并支持在线扩容、卷下线与数据再平衡——不需要停机迁移整个网盘。

### 它不是什么

- 不是「同时登录百度网盘 / OneDrive / Google Drive」的聚合客户端。
- 不是 POSIX 一致性文件系统（不追求 `xfstests` 全绿），语义按**网盘**设计：文件级操作、版本、分享、回收站。这让我们可以放弃大量 POSIX 约束换取性能与实现简单度。
- 不是对象存储服务器。对象存储由外部提供，本项目只做「网盘语义 + 编排」。

---

## 设计目标与非目标

### 目标

| # | 目标 |
|---|---|
| G1 | **元数据/数据分离**：元数据在 SlateDB，数据在对象存储，二者可独立扩展与备份 |
| G2 | **多后端**：单实例支持多个对象存储卷，用户可直接扩容而不停服 |
| G3 | **高性价比扩容**：冷数据放便宜后端，热数据放高吞吐后端 |
| G4 | **冗余可配**：单副本 → 卷间多副本 → 纠删码，按目录/租户配置 |
| G5 | **崩溃安全**：任何时刻断电不产生悬空指针、不丢已确认写入 |
| G6 | **端到端加密**：服务端加密每个块，密钥不出服务端 |
| G7 | **单二进制部署**：`fog-drive` 一个可执行文件即可跑起完整服务 |
| G8 | **桌面优先体验**：Tauri 客户端直连服务端，任务队列可离线排队 |

### 非目标（当前阶段）

- 完整的 POSIX 语义（硬链接上限、`mmap`、文件锁、原子 `rename` 的严格保证）
- 多写者并发（v1 采用**单写者 + epoch fencing**，如 ZeroFS 的做法）
- 跨区域强一致复制
- 内置对象存储服务（不做 RustFS 的 S3 网关角色）

---

## 架构总览

```mermaid
flowchart TB
  subgraph Clients["客户端层"]
    Desktop["Tauri 桌面端<br/>(文件管理 / 传输队列 / 存储池管理)"]
    Web["Web UI"]
    WebDAV["WebDAV"]
    CLI["fog-drive CLI"]
  end

  subgraph Server["fog-drive-server (Rust, 单进程)"]
    API["API 层<br/>HTTP + gRPC + WebDAV"]

    subgraph Core["fog-drive-core"]
      VFS["命名空间 / VFS"]
      Chunk["Chunk / Slice 管理器"]
      Cache["缓存层<br/>内存块缓存 + 本地磁盘缓存"]
      Codec["压缩 + 加密"]
      Place["放置策略<br/>+ 再平衡器 + GC"]
    end

    Meta["fog-drive-meta<br/>元数据引擎 (SlateDB)"]
  end

  subgraph Pool["存储池（一个实例可配多个）"]
    V1["Volume A<br/>S3"]
    V2["Volume B<br/>R2 / OSS"]
    V3["Volume C<br/>本地目录 / MinIO"]
  end

  MStore[("元数据卷<br/>独立对象存储前缀")]

  Desktop --> API
  Web --> API
  WebDAV --> API
  CLI --> API

  API --> VFS
  VFS --> Meta
  VFS --> Chunk
  Chunk --> Cache
  Chunk --> Codec
  Codec --> Place
  Place --> V1
  Place --> V2
  Place --> V3
  Meta --> MStore
```

**关键分界**：元数据永远只落在一个后端（SlateDB 的约束：单写者 + 需要条件写），数据块可以落在任意多个卷。这是「数据可随意扩容、元数据保持单一真相源」的前提，见 [元数据层](#元数据层slatedb)。

---

## 存储模型：文件 → Chunk → Slice → Block

沿用 JuiceFS 经过验证的四层结构，它同时解决了**大文件随机读写**和**对象存储最小写入单元**的矛盾。

```mermaid
flowchart LR
  F["文件 inode<br/>size = 150 MiB"] --> C0["Chunk 0<br/>0 – 64 MiB"]
  F --> C1["Chunk 1<br/>64 – 128 MiB"]
  F --> C2["Chunk 2<br/>128 – 150 MiB"]

  C1 --> S1["Slice #7<br/>覆盖写 8 MiB @ +16 MiB"]
  C1 --> S2["Slice #3<br/>顺序写 64 MiB"]

  S2 --> B1["Block 4 MiB"]
  S2 --> B2["Block 4 MiB"]
  S1 --> B3["Block 4 MiB"]
```

| 层 | 说明 | 决策 |
|---|---|---|
| **Chunk** | 文件按固定大小切分（默认 64 MiB），只作**定位用**，不随写入变化 | 固定不变 → 偏移量 O(1) 定位 |
| **Slice** | 一次连续写入的产物，属于某个 chunk，**可重叠**；读时取「最上层」的 slice | 避免原地修改对象存储的块 |
| **Block** | 物理存储单位（默认 4 MiB），压缩加密后成为一个对象 | 小到可并发上传、大到不吃 API 次数 |
| **Object Key** | `blocks/{vol}/{sha256[0..2]}/{sha256[2..4]}/{block_id}` | 打散前缀避免单个分区热点 |

**为什么 slice 允许重叠**：对象存储不支持原地改写。若同一区域反复写，就会堆叠出多个 slice；读时按「最新优先」取，代价是碎片化。因此需要**异步 slice 压缩（compaction）**，把同一 chunk 内的重叠 slice 合并成一份新的大对象，再释放旧 block（引用计数归零）。这是 JuiceFS 的成熟做法，我们直接借用。

**小文件问题**：小于 4 MiB 的文件会产生小于 block 尺寸的对象，造成对象数量爆炸。缓解手段：

1. 写入缓冲（默认 64 MiB / 或 5s 超时才 flush），把小文件攒成一个大对象；
2. 每个对象内部做**小文件打包（pack）**：多个小文件共用一个物理对象，元数据记录 `(object_id, offset, len)`；
3. 后台 `packer` 任务把大量碎片块重打成满块。

---

## 元数据层（SlateDB）

[SlateDB](https://github.com/slatedb/slatedb) 把 LSM 树直接写在对象存储上：写先入内存 WAL + MemTable，周期性 flush 成 SST；读走 block cache / bloom filter / 本地 SST 缓存。它不需要额外数据库进程，这是选它的主要理由。

### 为什么是 SlateDB

| 优点 | 代价 |
|---|---|
| 无独立元数据库进程，全部状态在对象存储 | 每次 PUT 有几十到几百毫秒延迟 |
| 容量无上限，天然多副本（对象存储自身冗余） | 按请求计费，元数据写放大直接等于账单 |
| 与 ZeroFS 相同的技术路线，生态在快速成熟 | 单写者模型，需要 epoch fencing |
| Apache-2.0 | API 尚未稳定（允许破坏性变更） |

> **必须承认的取舍**：SlateDB 把「元数据也放在对象存储」的代价转嫁成了**元数据写延迟**。网盘场景的元数据写（重命名、移动、创建目录）比块写频繁得多，因此本项目的元数据层必须做**写聚合**（见下），并且要在设计与实测中持续验证 `p99` 是否可接受。这是整个方案最大的技术风险。

### 键空间设计

所有键使用**大端序编码的数值**，保证字典序等于数值序，从而支持范围扫描。

```
# inode
i/{inode_id:u64}                      -> InodeRecord{ kind, mode, uid, gid, size, nlink,
                                                   atime, mtime, ctime, crtime,
                                                   parent, ext{...} }

# 目录项（名称 → inode）
d/{parent:u64}/{name}                 -> inode_id:u64

# 块指针（每个 chunk 一条，内含有序 slice 列表）
c/{inode:u64}/{chunk:u32}             -> Vec<SliceRef{ slice_id, offset, len, written_at }>
s/{slice_id:u128}                     -> Vec<BlockRef{ block_id, len, offset }>

# 物理块（引用计数 + 物理位置）
b/{block_id:u128}                     -> BlockMeta{ volume, object_key, size, codec,
                                                   checksum, refcnt, state }

# 扩展属性 / 符号链接
x/{inode:u64}/{name}                  -> bytes
l/{inode:u64}                         -> target: String

# 网盘语义
v/{inode:u64}/{version:u32}           -> VersionSnapshot{ chunk_map_ref, size, mtime }
trash/{inode:u64}                     -> TrashEntry{ original_parent, original_name, deleted_at }
share/{token}                         -> ShareEntry{ inode, mode, expires_at, password_hash }
q/{uid:u32}                           -> QuotaUsage{ used_bytes, used_inodes }

# 事务与运行时
gen/epoch                             -> u64            # 写者代数，fencing 用
gcq/{seq:u64}                         -> GcTask{ block_id, not_before }
sess/{session_id}                     -> Session{ client, expires_at }
```

**设计要点**

- `d/{parent}/{name}` 让「列目录」变成一次前缀扫描，`rename` 只需一次 `delete` + 一次 `put`。
- `b/` 表是**间接层**：block 可以搬家（卷下线、再平衡），只需改这张表，不碰 `c/` `s/`。
- `refcnt` 支持块复用与安全删除，配合 `gcq` 做到延迟回收。

### 原子性与事务

SlateDB 提供 `WriteBatch`（同一批次内原子）。网盘的关键不变量：

| 操作 | 保证方式 |
|---|---|
| 创建文件 / 目录 | 一个 batch 写 `i/` + `d/` |
| 重命名 | 一个 batch：`delete d/old` + `put d/new` + `put i/` 更新 parent |
| 提交写入 | **先写数据对象（幂等 key），后提交元数据 batch** |
| 删除文件 | batch 删 `i/` `d/` `c/`，同时把 block 移入 `gcq` |
| 版本快照 | `v/` 记录指针，chunk 表不可变，天然 MVCC |

跨多个不相关键树的复杂事务（如「移动整个目录 + 更新配额 + 记审计日志」）仍可能分段。v1 的策略是：**只允许单 batch 原子操作，多步操作写补偿日志**（`journal/{txn_id}`），启动时重放修复；不引入分布式事务。

### 写聚合（降低元数据成本）

```
元数据写请求 → 内存 write buffer → (flush_interval / 字节阈值 / fsync 请求) → SlateDB WriteBatch
```

- 默认 `flush_interval_ms = 200`，`max_unflushed_bytes = 64 MiB`。
- 客户端显式 `fsync` 时才阻塞到 WAL 落盘。
- 崩溃可能丢失最多 `flush_interval` 窗口内的**元数据**更新。对网盘来说通常是可接受的（等价于「最后几秒的操作回滚」），可通过配置收紧到 20ms 换取更强持久性，代价是对象存储请求数上升。
- 元数据存储必须支持**条件写**（`put-if-not-exists`）用于 fencing；若后端不支持，配置外部锁（Redis）兜底。

---

## 多对象存储与存储池

这是本项目区别于 JuiceFS / ZeroFS 的核心能力。

### 概念

```
StoragePool (一个实例可建多个池)
└── Volume (数据卷 = 一个对象存储的 bucket + 前缀 + 凭据 + 权重)
     └── Blocks (物理数据对象)
```

- **Volume**：最小扩容单位。可以是 S3、R2、OSS、MinIO、RustFS、本地目录，甚至是另一台机器上的共享存储。
- **Pool**：一组同冗余策略的 Volume 集合。不同池承载不同数据（例如 `pool-hot` 与 `pool-archive`）。
- **Placement Policy**：决定一个新 block 落在哪几个 Volume。

### Volume 生命周期

```mermaid
stateDiagram-v2
  [*] --> Pending
  Pending --> Active: 校验连通性 + 写入探测
  Active --> Draining: 管理员下线 / 容量耗尽
  Draining --> Sealed: 数据全部迁出
  Sealed --> [*]: 移除
  Active --> Degraded: 某副本不可达
  Degraded --> Active: 修复完成
```

- `Active` 才接受新写入。
- `Draining` 拒绝新写入，后台把 block 复制到其它 Active 卷，完成后改 `b/` 表并删除旧对象。
- `Sealed` 只读（保留给需要长期保存的历史数据）。

### 放置策略

| 策略 | 说明 | 适用 |
|---|---|---|
| `single` | 每个 block 存 1 份 | 开发 / 已有强冗余的云存储 |
| `replicated(n)` | 每个 block 存 n 份，分散到不同 Volume（尽量不同 provider/region） | 默认 |
| `ec(k,m)` | 纠删码（k 数据 + m 校验） | 大容量冷数据，后期实现 |

选择 Volume 的加权规则（`replicated`）：

```
score(v) = w_weight(v) · free_ratio(v) · health(v) · locality(v) − recent_write_pressure(v)
```

- 不在**同一故障域**重复选卷（provider / region / 账号 作为故障域标签）。
- 高吞吐卷优先承接热数据，冷数据按 `storage_class` 下沉。

### 在线扩容与再平衡

1. 新增 Volume → 标记 `Active`，新写入立即受益（**零等待扩容**）。
2. 后台 `rebalancer` 以低优先级（限速、可暂停）把旧 block 迁移过去，目标是让各卷使用率落在均值的 ±10%。
3. 迁移是**先复制、后切换指针、再删除**，任何时刻都有完整副本 → 迁移过程可随时中断。
4. 卷退役 = 强制再平衡到其它卷 → `Sealed` → 移除。

### 冗余与修复

参考 RustFS 的思路：**每个 block 有期望副本数，后台扫描器持续对账**。

- `scrubber`：周期性抽样读取 block，校验 checksum，发现损坏则从其它副本重建。
- `reconciler`：对比 `b/` 表与对象存储实际存在性，补缺失副本、清孤儿对象。
- 修复任务与用户 I/O 共享带宽，按优先级队列调度（P0 用户请求 / P1 修复 / P2 再平衡 / P3 GC）。

---

## 读写路径与崩溃一致性

### 写入

```mermaid
sequenceDiagram
  participant C as 客户端
  participant S as server
  participant V as Volume (对象存储)
  participant M as SlateDB

  C->>S: PUT content (offset, bytes)
  S->>S: 追加到内存 write buffer
  S-->>C: 202 Accepted

  Note over S: flush 触发（大小 / 时间 / fsync）
  S->>S: 切 slice → block，压缩 → 加密 → 计算 checksum
  S->>V: 并发 PUT（幂等 key，multipart）
  V-->>S: OK
  Note over S,V: 数据先落盘，元数据后提交
  S->>M: WriteBatch: 新增 slice / block 指针
  M-->>S: durable
  S->>C: 事件：已持久化
```

**不变式**：任何时刻，对象存储里存在的 block 一定 ≥ 元数据中引用的 block。反向（元数据指向不存在的对象）会被彻底禁止，因此崩溃后最坏结果是**孤儿对象**（由 reconciler 清理），而不是**读出错**。

### 读取

```
offset → chunk_index → c/ 取 slice 列表（内存缓存）
       → 取覆盖该偏移的「最新 slice」
       → s/ 取 block 列表 → 查 block cache（内存 → 本地磁盘 → 远程 GET）
       → 解密 → 解压 → 返回
```

- **顺序读探测**：命中顺序模式时预取后续 block（默认 4 个）。
- **多副本读**：`replicated` 策略下按 RTT 选择最快副本，失败自动重试其它副本。

### 删除与 GC

1. 删除 = 元数据中移除引用 + block 的 `refcnt--`。
2. `refcnt == 0` 的 block 进入 `gcq`，**延迟 N 小时**（默认 24h）后才真正 `DELETE` 对象。延迟窗口保护「刚删又恢复」以及并发读写竞态。
3. `trash` 中的文件在过期前不递减 refcnt。

---

## 性能设计

参考 JuiceFS 的成熟经验，加上对象存储场景的针对性优化。

| 层次 | 手段 | 说明 |
|---|---|---|
| 写入 | **Write buffer** | 攒大批再上传，减少小对象与 API 调用 |
| 写入 | **并发 multipart** | 单个大 block 内部并发上传分片 |
| 写入 | **幂等 key** | block key 由内容哈希派生，重试安全 |
| 元数据 | **写聚合 batch** | 把 N 次元数据变更压成 1 次 SlateDB 写 |
| 元数据 | **inode / dentry 缓存** | 带 TTL 与失效通知（`ls`、`stat` 高频） |
| 元数据 | **负缓存** | 缓存「不存在」结果，防止探测型流量打爆后端 |
| 读取 | **三级缓存** | 内存 LRU-2Q → 本地磁盘（可配 SSD）→ 远程 GET |
| 读取 | **预读** | 顺序模式检测 + 可配置预读深度 |
| 读取 | **Range GET 合并** | 相邻小 block 一次 GET（SlateDB 也有类似优化思路） |
| 后台 | **slice compaction** | 合并重叠 slice，降低读放大与对象数量 |
| 后台 | **小文件打包** | 提高对象平均体积，降低 API 费用 |
| 后台 | **限速调度** | 后台任务永不抢占用户 I/O 带宽 |
| 系统 | **io_uring（Linux）** | 本地磁盘缓存读写走 io_uring；其它平台用 tokio::fs |
| 系统 | **零拷贝** | 加密/压缩流水线内部避免多余 memcpy |

**可预期的性能画像（需实测，不作为承诺）**

- 大文件顺序写：受限于对象存储上传带宽与并发度，接近单卷上限。
- 小文件写：取决于 buffer 命中率，目标是**把 4 KiB 写入放大控制在 1 次元数据写 + 1/N 次对象写**。
- 元数据密集操作：`ls` 大目录是本方案的弱项（前缀扫描 + 分页），需要 inode 缓存与目录分片支持。

---

## 加密与压缩

- **压缩**：`zstd`（默认 level 3）或 `lz4`，**先压缩后加密**。codec 记录在 `BlockMeta`，可随时更换，无需迁移。
- **加密**：`XChaCha20-Poly1305`，每块独立 nonce。主密钥经 `Argon2id` 从用户口令派生，数据密钥由主密钥包裹。
- **密钥层级**：`KEK(用户口令) → DEK(每池/每目录) → per-block nonce`。轮换 KEK 只需重包裹 DEK，不重写数据。
- **完整性**：block 内容做 `BLAKE3` 校验，存于 `BlockMeta`；scrubber 定期抽检。
- **去重（可选）**：若开启，block key 使用明文 `BLAKE3` 前 16 字节作为内容地址，需接受「同内容共享块」的侧信道风险（跨租户默认关闭）。

---

## 网盘特性

这些是「网盘」相对「文件系统」多出来的语义，都建在不可变数据 + 元数据版本之上，实现成本低。

| 功能 | 实现方式 |
|---|---|
| **回收站** | `trash/` 表 + 过期时间；数据块在清理前不释放 |
| **版本历史** | `v/{inode}/{version}` 快照 chunk 指针（不可变，天然 MVCC） |
| **分享链接** | `share/{token}`：只读/可写、有效期、可选口令、下载次数限制 |
| **秒传 / 去重** | 客户端先算 `BLAKE3`，元数据命中则仅建指针（需显式开启） |
| **配额** | `q/{uid}` 计数，写路径前置校验，异步校准 |
| **多租户** | 每个租户独立顶层 inode + 独立池策略 |
| **限速** | token bucket，按用户/租户/IP 三维度 |
| **审计日志** | 写路径旁路记录到独立 keyspace，异步导出 |

---

## 对外接口与客户端

| 接口 | 用途 | 阶段 |
|---|---|---|
| **HTTP REST + JSON** | 桌面端 / Web 的主接口 | v1 |
| **WS / SSE 事件流** | 传输进度、任务状态、他人变更通知 | v1 |
| **WebDAV** | 让 Finder / 资源管理器 / 第三方 App 直接挂载 | v1 |
| **gRPC** | 服务间、后续同步客户端 | v2 |
| **S3 Gateway** | 用 S3 客户端访问网盘内容 | v3 |
| **FUSE / WinFsp 挂载** | 像本地盘一样用 | v3（需评估 POSIX 成本） |

### Tauri 桌面端

- 文件管理器（网格/列表、拖拽上传、右键菜单、多选批量操作）
- 传输中心（队列、限速、断点续传、失败重试）
- 存储池面板（各卷用量、健康、迁移进度）
- 本地同步文件夹（后续，参考 `fog-drive-sync`）
- 托盘常驻 + 系统通知

技术栈：Rust 后端（复用 `fog-drive-core` 只读部分或走 HTTP）+ Tauri 2 + 前端框架（TBD）。

---

## 工作区结构

```
fog-drive/
├── Cargo.toml                  # workspace
├── crates/
│   ├── fog-drive-core/         # 命名空间 / VFS / chunk→slice→block 映射
│   ├── fog-drive-meta/         # SlateDB 封装 + keyspace schema + 事务
│   ├── fog-drive-storage/      # object_store 适配、Volume / Pool、放置策略
│   ├── fog-drive-codec/        # 压缩 / 加密 / 校验
│   ├── fog-drive-cache/        # 内存块缓存 + 本地磁盘缓存
│   ├── fog-drive-tasks/        # 任务调度：compaction / rebalance / scrub / gc
│   ├── fog-drive-server/       # HTTP / WebDAV / 事件流
│   ├── fog-drive-cli/          # 运维命令行
│   └── fog-drive-sync/         # 双向同步客户端（后期）
├── apps/
│   ├── desktop/                # Tauri 应用
│   └── web/                    # Web UI
├── docs/
│   ├── architecture.md
│   ├── metadata-schema.md
│   └── adr/                    # 架构决策记录
└── benches/
```

典型依赖：`tokio`、`object_store`、`slatedb`、`zstd`、`chacha20poly1305`、`blake3`、`serde`、`axum`、`tonic`。

---

## 配置示例

以下是未来架构示例，并非当前 `fd.sm` 格式。其中 200 GiB 磁盘缓存尚未实现；
计划中的断点续传上传缓存是另一项功能，默认上限为 1 GiB。当前配置格式见
[元数据配置](docs/metadata.zh-CN.md)。

```toml
[server]
listen = "0.0.0.0:8420"
data_dir = "/var/lib/fog-drive"

[filesystem]
chunk_size = "64MiB"
block_size = "4MiB"
max_file_size = "16TiB"

# ── 元数据：只能有一个后端（SlateDB 单写者） ─────────────
[meta]
scheme = "s3"
bucket = "fog-meta"
prefix = "cluster-main"
endpoint = "https://s3.us-east-1.amazonaws.com"
region = "us-east-1"
flush_interval_ms = 200
max_unflushed_bytes = "64MiB"
# 后端不支持 conditional PUT 时用外部锁
# lock_url = "redis://127.0.0.1:6379"

[meta.credentials]
access_key_id = "${AWS_ACCESS_KEY_ID}"
secret_access_key = "${AWS_SECRET_ACCESS_KEY}"

# ── 缓存 ────────────────────────────────────────────
[cache]
memory_size = "1GiB"
disk_dir = "/var/cache/fog-drive"
disk_size = "200GiB"

# ── 编解码 ──────────────────────────────────────────
[codec]
compression = "zstd-3"
encryption = "xchacha20-poly1305"

# ── 存储池（可配多个） ────────────────────────────────
[[pools]]
name = "pool-hot"
placement = "replicated"   # single | replicated | ec
copies = 2
failure_domains = ["provider", "region"]

[[pools.volumes]]
name = "vol-s3-a"
scheme = "s3"
bucket = "fog-data-a"
prefix = "blocks"
region = "us-east-1"
weight = 100
fault_domain = { provider = "aws", region = "us-east-1" }

[[pools.volumes]]
name = "vol-r2-b"
scheme = "s3"
endpoint = "https://<account>.r2.cloudflarestorage.com"
bucket = "fog-data-b"
prefix = "blocks"
weight = 100
fault_domain = { provider = "cloudflare", region = "auto" }

[[pools]]
name = "pool-archive"
placement = "single"
storage_class = "STANDARD_IA"

[[pools.volumes]]
name = "vol-local"
scheme = "file"
root = "/mnt/bigdisk/fog"
weight = 10
```

---

## 与同类系统对比

| 维度 | JuiceFS | ZeroFS | RustFS | **fog-drive** |
|---|---|---|---|---|
| 定位 | 通用 POSIX 文件系统 | S3 上的 POSIX 文件系统 | 对象存储服务器 | 自托管网盘引擎 |
| 元数据 | Redis / TiKV / SQL | SlateDB | 自有 EC 格式 | **SlateDB** |
| 数据卷 | 单桶 | 单桶 | 本地盘池 | **多对象存储池** ⭐ |
| 冗余 | 依赖底层存储 | leader/standby | EC + 复制 | 卷级复制 → EC |
| 访问协议 | FUSE / SDK / S3GW | NFS / 9P / NBD | S3 API | HTTP / WebDAV / 桌面端 |
| POSIX 严格性 | 高 | 高 | — | 宽松（网盘语义） |
| 版本/分享/回收站 | 部分 | 无 | 对象版本 | **一等公民** |
| 许可 | Apache-2.0 | AGPL-3.0 | Apache-2.0 | AGPL-3.0（双许可） |

一句话定位：**ZeroFS 的元数据路线 + JuiceFS 的分块策略 + RustFS 的多卷冗余思想，组合成一个面向终端用户的网盘。**

---

## 关键技术决策与取舍

| # | 决策 | 理由 | 代价 / 风险 |
|---|---|---|---|
| D1 | 元数据用 SlateDB | 无独立 DB 进程，状态全在对象存储，备份=复制桶 | 元数据写延迟高、请求计费；SlateDB API 未稳定 |
| D2 | 元数据单后端，数据多后端 | SlateDB 单写者 + 条件写约束 | 元数据无法按卷扩容，需靠 compaction 与缓存 |
| D3 | 数据先写、元数据后提交 | 崩溃只产生孤儿，不产生悬空指针 | 需要 reconciler 清理孤儿对象 |
| D4 | Chunk/Slice/Block 四层 | 兼顾大文件随机写与对象存储最小单元 | 需要后台 compaction，实现复杂度高 |
| D5 | 单写者 + epoch fencing | 避免多写者破坏 LSM 元数据 | 高可用只能做 leader/standby 切换 |
| D6 | 放弃严格 POSIX | 网盘语义更简单，性能更好 | 不能无痛挂载为开发用文件系统 |
| D7 | Rust + Tauri | 内存安全、单二进制、桌面端复用 Rust | Tauri 前端生态与打包仍需投入 |
| D8 | 宽松元数据持久性（200ms 窗口） | 显著降低元数据请求成本 | 断电可能回滚最后几秒操作（可配置收紧） |

---

## 内部工作记录

内部工作记录——已知风险、待决问题、命名与商标讨论，以及从本文档推导出的评审要点——统一维护在 [`.github/agents/fog-drive-architect.agent.md`](./.github/agents/fog-drive-architect.agent.md)。这些内容属于「进行中的决策材料」而非产品文档，因此不放在 README。

---

## 路线图

| 里程碑 | 内容 | 交付判定 |
|---|---|---|
| **M0 地基** | workspace 骨架、`Volume` 抽象、SlateDB keyspace、单卷 CRUD | 能对 MinIO 存/取/删文件，重启后元数据完好 |
| **M1 引擎** | chunk/slice/block、写缓冲、compaction、三级缓存 | 大文件随机写读写正确，崩溃恢复无悬空指针 |
| **M2 多卷** | 多 Volume、replicated 放置、在线扩容、再平衡、scrub | 新增卷后自动分流，下线卷数据零丢失迁出 |
| **M3 服务** | HTTP API、WebDAV、鉴权、事件流、CLI | 能用 curl / Finder 操作网盘 |
| **M4 体验** | Tauri 桌面端、传输中心、存储池面板 | 桌面端完成日常上传下载与池管理 |
| **M5 增强** | 版本历史、分享、回收站、秒传、配额 | 网盘功能完整 |
| **M6+** | 纠删码、S3 Gateway、FUSE 挂载、同步客户端 | 按需 |

持久本地上传缓存和断点续传尚未实现；计划的本地上传缓存默认上限为 1 GiB。
使用 `fd get file /网盘路径` 查看文件信息，添加 `--to 本地路径` 下载；
使用 `fd apply -f 本地路径 --dest /网盘路径` 上传文件或目录。
运行 `fd gc` 或 `fd gc --orphans` 前必须停止其他写入及维护命令；目前没有跨进程 GC 保护。

---

## 开发

```bash
# 环境要求
#   最低：Rust 1.85+（由 edition 2024 与 tokio 的 MSRV 决定的硬下限）
#   推荐：最新 stable（本文写作时为 1.100+）
git clone https://github.com/fog-drive/fog-drive.git
cd fog-drive

# 构建
cargo build --workspace

# 测试
cargo test --workspace

# 本地跑一个 MinIO 作为数据卷
docker run -d -p 9000:9000 -e MINIO_ROOT_USER=minioadmin \
  -e MINIO_ROOT_PASSWORD=minioadmin minio/minio server /data

# 启动服务
cargo run -p fog-drive-server -- -c ./fog-drive.toml
```

---

## License

`fog-drive` 采用 **GNU Affero 通用公共许可证 v3.0**（[AGPL-3.0](./LICENSE)）。

```
Copyright (C) 2026 <版权持有人>

本程序是自由软件：你可以依据自由软件基金会发布的 GNU Affero 通用公共
许可证（第 3 版或你选择的任何更新版本）的条款重新分发和/或修改它。

本程序的分发是希望它有用，但不提供任何担保；甚至不提供适销性或特定
用途适用性的默示担保。详见 GNU Affero 通用公共许可证。
```

### AGPL-3.0 在实际场景中意味着什么

| 你的使用方式 | 是否允许 | 义务 |
|---|---|---|
| 个人自建自用 | ✅ 可以 | 无 |
| 公司内部使用 | ✅ 可以 | 无 |
| 修改后私下保留改动 | ❌ 不行 | 必须向通过网络使用它的用户提供修改后的源码 |
| 作为公开的托管服务运营 | ✅ 可以 | 必须公开你的修改 |
| 嵌入闭源产品 | ❌ 不行 | 需要购买商业授权 |

一句话：**自用免费，改完当成生意来卖不行。** AGPL 第 13 条堵上了 GPL 留下的「SaaS 漏洞」——只要你通过网络向他人提供服务，就必须向他们提供对应的源码。

### 商业授权

本项目采用**双许可**模式。无法接受 AGPL-3.0 义务的公司（例如要嵌入闭源产品，或公司法务禁止使用 AGPL）可以购买**商业授权**，从而免除 copyleft 约束。

商业条款请联系 `<license@example.com>`。这部分收入用于支持社区版的持续开发。

### 为什么不用宽松许可证

若采用 MIT / Apache-2.0，任何云厂商都可以 fork `fog-drive`、包装成付费服务售卖，且不回馈一行代码，而维护成本由社区版承担。AGPL-3.0 完整保留了自建自用与内部使用的自由，同时让托管服务市场的竞争保持公平。

### 第三方组件

依赖均按其自身许可证使用，全部与 AGPL-3.0 兼容：

| Crate | 许可证 |
|---|---|
| `slatedb` | Apache-2.0 |
| `object_store` | Apache-2.0 |
| `tokio` | MIT |
| `axum` / `tonic` | MIT |
| `zstd` | BSD-3-Clause / MIT |
| `chacha20poly1305` | Apache-2.0 / MIT |
| `blake3` | CC0-1.0 / Apache-2.0 |

署名信息汇总在 [`NOTICE`](./NOTICE) 中。

> ZeroFS 同为 AGPL-3.0。本项目仅参考其公开设计思想，不复制其代码。

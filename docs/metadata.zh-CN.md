# 元数据设计

元数据分为两层，所有者不同：

| 层 | 所有者 | 回答的问题 | 存放位置 |
|---|---|---|---|
| **超级元数据** | 人 / CLI 启动引导 | 存储*在哪里* | 一个小的本地文件 |
| **键空间记录** | 引擎 | 存储里*有什么* | 对象存储上的 SlateDB（见 `docs/metadata-schema.md`） |

超级元数据（简称**超元**）存在的原因是：引导期的两个问题——元数据落在哪个后端、数据放在哪些桶里——内容极轻但丢了致命。这几百字节的 TOML 必须放在存储**之外**：没有它，数据再完整也无法定位这个存储。

## 超元文件

- 默认路径 `./fd.sm`；可用 `--super-meta` 覆盖（环境变量 `FOG_DRIVE_SUPER_META`）。
- 由创建命令（`fd create metadata`、`fd create store`、`fd format`）和卷管理命令（`fd volume add` / `fd volume remove`）写入。
- 格式：TOML，人类可编辑，带版本号。
- **它存密钥。** 加密密钥与 S3 凭证都写在这里，一份文件即可定位并解密整个存储。按机密文件对待：不要进公开备份、限制文件权限、绝不贴进聊天。

```toml
schema_version = 1
store_id = "0000000000000000000001a25e995763"
created_at = 1796883437411

[meta]                          # SlateDB 键空间的地址
type = "file"                   # "file" | "s3"
path = 'C:\stores\fog\meta'     # 仅 file 后端使用

[[volumes]]                     # 数据卷；BlockMeta.volume 的名字在这里解析
type = "file"
name = "local"
path = 'D:\stores\fog\data'

[engine]
crypto_key = "my passphrase"    # 明文存文件；BLAKE3 哈希成引擎密钥
zstd_level = 3
block_cache_capacity = 256
replicas = 1                    # 每个块的副本数，每份落在不同卷
```

若元数据后端为 S3，`[meta]` 段改为携带 `name`、`endpoint`、`bucket`、`prefix`、`region`、`access_key_id`、`secret_access_key`（无 `path`）；每个 S3 数据卷的 `[[volumes]]` 条目携带同样的字段。

也可先单独配置元数据，再添加首个数据卷：

```powershell
fd create metadata --kind file --path .\meta
fd volume add 'file:local,.\data'
fd get files /
```

使用 S3 时，指定 `--kind s3 --endpoint ... --bucket ... --region ...`，可选
`--prefix`，并设置 `FOG_DRIVE_META_ACCESS_KEY` 和 `FOG_DRIVE_META_SECRET_ACCESS_KEY`
环境变量。默认不加密；`--encrypt` 需要 `FOG_DRIVE_CRYPTO_KEY`。也支持
`fd create metadata -f metadata.yaml`：

```yaml
apiVersion: fog-drive.io/v1alpha1
kind: Metadata
spec:
  backend:
    type: file
    path: ./meta
  encryption: false
```

S3 的 `backend` 字段格式与下方 Store 清单相同。包含 S3 凭证的清单以及生成的
`fd.sm` 均包含明文秘密，须限制访问且不要提交。创建元数据只写引导文件，不会连接
S3；添加首卷前不能使用需要打开存储的命令。旧的 `fd format` 和 `fd create store`
仍然可用。

使用命名参数一次性创建存储（缺少配置或口令时会进入交互提示）：

```bash
fd create store --super-meta ./fd.sm \
  --meta-kind file --meta-path /path/to/meta \
  --volume file:/path/to/data          # 卷名缺省为 "default"
# s3 元数据：命名 flag（推荐）
fd create store --super-meta ./fd.sm \
  --meta-kind s3 --meta-endpoint s3.example.com --meta-bucket my-bucket \
  --meta-prefix fd --meta-region us-east-1 --meta-key AKIA... --meta-secret ...
# 或用简写 spec：--meta s3:endpoint,bucket,prefix,region,key,secret
# 卷：--volume file:<root> / file:<name>,<root> / s3:<name>,<endpoint>,...
# 未提供元数据或数据卷配置时会交互式询问；部分 --meta-* 参数缺失时会报错。
# 口令：交互式掩码输入；脚本可用 FOG_DRIVE_CRYPTO_KEY 环境变量
```

也可以用 `fd create store -f store.yaml` 非交互式创建：

```yaml
apiVersion: fog-drive.io/v1alpha1
kind: Store
spec:
  meta:
    type: file
    path: ./meta
  volumes:
    - type: file
      name: local
      path: ./data
  replicas: 1
  zstdLevel: 3
  encryption: false
```

S3 后端使用 `type: s3`，并提供 `endpoint`、`bucket`、`region`、`access_key_id`、`secret_access_key`，可选 `prefix`；数据卷还需唯一的 `name`。配置文件含凭证时应限制访问，勿提交到版本库。`encryption: true` 要求设置 `FOG_DRIVE_CRYPTO_KEY`；口令和 S3 凭证仍以明文保存在超元文件中。`-f` 不能与配置参数混用，但可使用 `--super-meta` 和 `--force`。`fd format` 及不带参数的交互向导仍兼容。

创建命令只写入超元文件；下一次打开存储时才初始化键空间，并不验证 S3 连接。

### 字段说明

| 字段 | 含义 |
|---|---|
| `schema_version` | 超级元数据格式版本；读取方拒绝高于自身支持版本的文件 |
| `store_id` | 存储的稳定身份；即便恢复到新位置也永不更换 |
| `created_at` | 存储创建时间 |
| `[meta]` | SlateDB 键空间的地址（元数据后端） |
| `[[volumes]]` | 有序数据卷列表；名字把 `BlockMeta.volume` 映射为地址 |
| `[engine]` | 写入默认值与能力标记 |

### 规则

1. **超级元数据存密钥。** 加密密钥与 S3 凭证写在此文件中，一份文件即可定位并解密整个存储。按机密对待：不进公开备份、限制文件权限、绝不贴进聊天。丢的是地址还好办——换地址即可；丢的是密钥，加密数据就再也读不出来了。
2. **名字必须可解析。** `BlockMeta.replicas[]` 中的每个副本卷都必须匹配某个 `[[volumes]]` 的 `name`；`fsck` 强制检查。新增卷用 `fd volume add` 写超级元数据；下线旧卷先 `fd volume drain` 再 `fd rebalance`。键空间的 `vol/{name}` 记录保存 draining 标记，运行中的引擎无需重启就会停止往该卷写新块。
3. **前向兼容。** 读取方忽略未知字段；新增字段是非破坏性变更。删除或重新解释字段必须升版本。
4. **`format` 拒绝覆盖**已存在的超级元数据（除非强制）；超级元数据是信任根，绝不能被静默替换。
5. **迁移存储**（换盘、换桶）= 重写超级元数据 + 数据迁移，绝不是重写元数据。键空间从不存储后端地址；只存相对具名卷的对象键。

## 生命周期

```
创建     → 写超级元数据；打开存储时初始化键空间（根 inode、计数器、卷记录）
任意命令 → 读超级元数据 → 打开 [meta] 后端 → 打开 [[volumes]] → 执行命令
卷增/下线 → 增卷重写超级元数据；下线写 vol/{name} 的 draining 标记
rebalance → 复制副本到另一卷 → 提交 b/{block_id} → 删除旧对象
备份     → 超级元数据 + 元数据后端 + 卷对象（超级元数据即清单）
恢复     → 重写超级元数据指向恢复后的位置；保留 store_id
```

## 与键空间的关系

| 键空间记录 | 依赖超级元数据 |
|---|---|
| `b/{block_id}`（`BlockMeta.replicas[].volume/object_key`） | `[[volumes]]` 名字 → 地址 |
| `vol/{name}`（`VolumeRecord`） | `[[volumes]]` 名字 → 地址；记录本身是键空间状态 |
| 其余所有记录 | 间接：读取路径走 `d/` → `i/` → `c/` → `s/` → `b/` |

没有任何键空间记录存储完整后端地址；超级元数据是地址的唯一存放处，因此卷迁移只触碰一个文件。

## 待定问题

- 把超级元数据镜像进键空间（`meta/super-metadata` 记录）可以在只记得后端地址时重新发现整个存储；推迟到多机操作真正落地（M3+）再定。
- 超级元数据签名（用本地密钥对文件做 HMAC）暂不实现；当前文件权限需要由使用者限制。

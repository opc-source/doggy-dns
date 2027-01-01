# 配置热加载与插件资源复用

日期 2026-12-18 · 状态 已实现（2026-12-31 代码已合入；以 docs/contracts 为准） · 设计基线 `90e0b62` · 实现起点 `e198e10`

本文描述目标行为。当前已实现必填且唯一的插件名、本地 SIGHUP、DNS 与 MCP 共用快照、部分字段更新、SQL 轮询调频，以及 [Bootstrap 拆分、Nacos 2.x 配置中心和同源 LKG](../../configuration.md#nacos-runtime-configuration)。收尾阶段已落地 ACL/RRL/Views 在线切换与内核旁路发布、MCP `reload_config`/`get_reload_status`/`/readyz` 状态和 `dns.config.*` 指标。

实现时允许调整 TOML 和内部接口，不维护旧配置兼容层。每项行为落地时同步更新 [行为契约](../../../AGENTS.md)、回归测试、示例及对应用户文档。

## 1. 设计决定

- Local 与 Nacos 二选一。进程启动参数、本机资源和配置来源由本地 Bootstrap 管理。Nacos 只管理完整的 Runtime 文档。
- Nacos 不可达或 SDK 文档校验失败时允许无限期使用同一来源最近成功应用的配置（Last Known Good，LKG）。不修改启动文件，不按时间淘汰 LKG。
- 一次提交发布整份 Runtime。按字段选择最小更新范围。调节并发、容量和轮询周期时原地改资源，修改答案语义时切换请求持有的策略，只有构造参数变化才替换相应组件。
- DNS listener 和主运行时持续服务。每次用户态请求固定一个配置版本。已进入系统的请求可以按旧配置完成。动态数据、负载和后端健康状态仍可变化。
- XDP 答案沿用已有 TTL、stale 和 lease 规则。reload 不清表、不改缓存键、不新增缓存代次。ACL、RRL 和 view 选择必须同步更新。
- 配置提交只保证单进程一致性。集群内各节点独立收敛。版本号不参与 DNS 缓存键、SQL SOA serial 或 view ID 的计算。

## 2. 来源与配置边界

| 所有者 | 字段 |
|---|---|
| 本地 Bootstrap | `config.source`、`config.nacos`、`server` 的 socket、超时、worker、亲和性、TLS/HTTPS、`control`、`observability`、`xdp` |
| Runtime | `response.rotate_answers`、`middleware.logging`、`acl`、`rrl`、`views`、有序的 `plugins` |
| 进程临时覆盖 | MCP 的 ACL、RRL 和日志级别。重启清除 |

将原 `server.rotate_answers` 移到 `response`，将初始化日志输出使用的 `middleware.log_format` 移到 `observability.log_format`。移除预留的 `remote_config`。每个插件要求唯一、非空、区分大小写的 `name`，包括禁用项。名称用于匹配、诊断和控制面；链顺序仍完全由数组决定。名称不新增为指标标签。

### 2.1 示例

本地模式沿用启动指定的文件路径，省略 `config.source` 默认为 `local`。例如下列文件可由 SIGHUP 或 MCP 重新读取。

```toml
[config]
source = "local"

[server]
listen_addr = "0.0.0.0"
port = 53

[response]
rotate_answers = true

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["10.0.0.53:53"]
```

Nacos 模式的本地文件只包含 Bootstrap。以下路径指向独立可写状态目录，可将启动文件只读挂载。

```toml
[config]
source = "nacos"

[config.nacos]
server_addr = "${NACOS_SERVER_ADDR}"
namespace = "production"
group = "DNS"
data_id = "doggy-dns-runtime.toml"
cache_dir = "/var/lib/doggy-dns/config"

[server]
listen_addr = "0.0.0.0"
port = 53
```

对应的 Nacos 文档包含完整的 Runtime，每次发布均按完整文档解析。省略字段恢复默认值。

```toml
[response]
rotate_answers = true

[[plugins]]
name = "catalog"
kind = "sql"
database_url = "${DATABASE_URL}"
query_timeout_secs = 3
max_inflight_lookups = 256

[[plugins]]
name = "fallback"
kind = "forward"
upstream = ["10.0.0.53:53"]
```

### 2.2 解析规则

1. Local 一次读完整文件，拆分 Bootstrap 和 Runtime。Nacos 模式拒绝本地 Runtime 字段，远端拒绝所有 Bootstrap 字段，包括配置来源。按字段是否出现判定，显式写入默认值也不能越界。
2. 各文档保留未展开原文。复用 [配置加载](../../../crates/doggy-dns-basic/src/load.rs) 的 TOML 解析、环境变量展开和强类型校验。组合后检查跨段约束、feature、平台、插件字段、zone 所有权、view 和资源上限。禁用 ACL/RRL 也要校验。
3. Local 重读发现 Bootstrap 语义变化时整份返回 `restart_required`，列出字段路径。Nacos 模式所有在线触发都使用启动时固定的来源，更换本地 Bootstrap 需重启。任何模式都不部分应用。
4. 对补齐默认值、规范化 zone 和地址后的类型化配置比较。保留插件、上游及其他语义相关的顺序。比较展开后的值，原文摘要只用于来源追踪。仅注释或占位符拼写变化时更新已接受原文及 LKG，不重建资源、不递增运行代次。即使当前展开结果相同，也应保留新占位符供下次启动使用。
5. `roots` 在显式 reload 时读取一次并比较解析后的 hints，构造器复用这次读取结果。系统 hosts 和系统 resolver 配置仍在 native 实例构造时读取。首期不监听证书、hosts 或任意文件变化。

## 3. 运行时与发布协议

```mermaid
flowchart LR
    Local[本地文件] --> Coordinator
    Nacos[Nacos 权威读取] --> Coordinator
    LKG[同源 LKG] -->|冷启动不可达或文档无效| Coordinator
    Coordinator --> Plan[解析与字段差异]
    Plan --> Prepare[准备资源与校验]
    Prepare --> Commit[串行提交]
    Commit --> Current[ArcSwap 当前快照]
    Current --> DNS[DNS 请求]
    Current --> Admin[MCP 与状态采集]
    Commit -->|成功后| Persist[单写者保存 LKG]
```

### 3.1 一个入口，按请求固定版本

应用层持有一个 `ArcSwap<RuntimeSnapshot>`。快照关联版本、运行配置基线、有效策略、查询 handler、插件资源句柄、缓存管理入口和健康探针。只在控制面保留原文和脱敏信息。查询路径只借用查询所需部分。

- 在 [Runtime](../../../crates/doggy-dns-runtime/src/reload/coordinator.rs) 的请求入口取得一次拥有所有权的快照，在选择 view 之前完成。TCP 连接上的每条消息分别取版本。沿用 core 的分发顺序、响应标志、RRL 和 middleware 契约。前后钩子使用同一组 middleware。
- `flush_cache` 每次调用固定一个快照，名称校验、view、清理句柄和至多 16 个并发 refresh 使用同一版本，返回执行版本。已开始的旧调用可完成，不能通过二次加载拿到新插件句柄。共享缓存仍受正常 purge 规则约束。
- `get_config`、`/readyz`、SQL 采集和插件诊断从同一入口读。异步采集结果携带资源身份，旧任务不能覆盖同名新资源的状态。新资源首次采集前显示待采集。
- 保留进程级轮转游标、限流计数、telemetry provider 和 XDP manager。重组 middleware 时保留 metrics 与 XDP writer 的顺序。插件链变化重新计算 RA 所需的 resolver 存在标记。
- 应用层组合资源，core 不依赖具体数据库、Nacos 或控制面类型。启动和 reload 共用插件构造函数，移除当前在 [main.rs](../../../src/main.rs) 分别长期持有多套插件列表的做法。

### 3.2 单写者与候选构建

| 阶段 | 行为 | 失败处理 |
|---|---|---|
| 触发 | SIGHUP、MCP、Nacos 通知、重连、定期核对共用协调器。通知仅置 dirty，最多一个执行中和一个待处理信号 | 关闭时停止接收 |
| 读取 | 从唯一来源读取完整内容。Nacos 复用同一个 ConfigService，注册监听后立即复读，通知、SIGHUP 和定时检查均读取 SDK 当前可见的版本 | 在线保留当前版本，不在线回退 LKG |
| 计划 | 解析、校验、按插件名匹配，合并字段动作，计算受影响资源、缓存和内核策略 | 返回字段路径，隐藏值 |
| 准备 | 在管理侧异步构造新资源、预编译策略、预留内存、检查依赖。阻塞 I/O 移出 DNS worker。新后台任务尚不发布 | 释放候选专属资源，复用资源零修改 |
| 复核 | 检查来源修订、当前版本、临时覆盖和 SQL 元数据版本。构建期间有通知则重读，内容变化丢弃旧候选 | 重算受影响计划，禁止过时构建覆盖新状态 |
| 提交 | 按 §3.3 和 §6 完成必要的内核旁路、一次快照发布及资源调节 | 发布前失败保留旧版；发布后单独报告持久化或内核降级 |
| 收尾 | 激活新任务，停止退役任务继续调度，保存 LKG，更新状态。dirty 时再读一次 | 重试失败的收尾工作，不回滚已发布版本 |

远程请求必须有超时。建议首次读取上限 5 秒，断线重试从 1 秒指数退避到 60 秒并加抖动，在线每 60 秒核对一次。这些为首版建议值。一次只允许一个昂贵候选构建，合并相同通知。来源在最后一次读取之后仍可能变化，靠下一轮核对收敛。管理线程不得在构建、等待 DNS 查询或写磁盘期间持有提交锁。

### 3.3 哪些值允许原地修改

按参数的作用划分更新方式。实现应提供有约束的更新方法，避免对共享插件暴露任意 `&mut PluginConfig`。

| 方式 | 实现与生效边界 |
|---|---|
| 复用 | 直接复用现有 Arc。只改顺序时重排引用 |
| 原地调节 | 并发门、容量、定时器提供 `set_limit`、`resize`、`set_interval`。本次提交之后的调度按新值执行，存量工作自然完成 |
| 换策略 | 为新快照创建小型不可变参数或适配器，共享已有客户端、缓存和数据。单个请求的相关字段同时切换 |
| 换组件 | 只替换绑定构造参数的 resolver、连接池、执行器、索引或缓存。保留无关资源 |
| 换实例 | 新增、改名、改变 kind 或数据源身份时构建独立实例。旧实例排空后释放 |

**提交边界。** 在准备阶段生成已经校验的更新命令，禁止提前调用共享资源的 setter。提交区只执行有界、无 I/O、无失败返回的本地切换。对需要精确同步的门限，提交者按插件名固定顺序持有受影响门的短锁，安装限额并发布快照后释放。请求只在申请该资源时短暂读门限，已进入的任务保留 permit。大规模淘汰和定时器通知放到发布后，使用版本防止旧通知覆盖新值。调度参数作用于共享资源，允许旧请求在发布后申请资源时受新限额约束。答案语义始终从请求快照读取。

同一插件多字段变化合并为一个资源计划。若重建组件已吸收该组件的新参数，跳过对旧组件的修改。独立变化仍分别执行。例如同时修改 recursive 的 roots 和并发，只构建一次 recursor，再对共享门调节一次。第二个插件构建失败时，第一个插件的限额和缓存不能提前变化。

## 4. 插件字段与最小更新范围

下表定义目标行为和需要新增的能力。现有构造器中的只读字段要先按资源边界拆开。每个 kind 在自己的 crate 内提供具体的 prepare/apply 方法，应用层按 kind 组合，不引入通用字符串 setter 或要求所有插件实现同一个生命周期 trait。

### 4.1 通用字段与 resolver

| 变更 | 最小动作 | 资源与缓存 |
|---|---|---|
| 只改顺序 | 按 name 重排 authority，重算 RA | 全部实例、后台任务和缓存复用 |
| 新增、启用（enabled = true） | 构建对应插件，发布后激活后台任务 | 其他插件不变 |
| 删除、禁用（enabled = false） | 从新链和管理列表移除，排空旧引用 | 禁用期间不维持隐藏实例 |
| 改 name 或 kind | 删除旧身份并新建 | 同名改变 kind 也禁止跨类型复用 |
| 两版均禁用 | 只更新配置记录 | 不建立连接 |
| resolver 的 zones、authoritative | 只换 ZoneScopedAuthority 或 ZoneAuthority 策略 | 保留 resolver、缓存和递归资源；越界查询仍为 Skip |
| native / forward 的 cache_size、min_ttl、max_ttl | 替换对应 Hickory resolver 和配套负 TTL 策略 | 这些值在构造时写入 ResolverOpts。只清该 resolver 的内部缓存 |
| forward 的 upstream | 比较解析后有序地址及端口，变化才重建 resolver | 禁止继承旧上游结果。其他 resolver 不动 |
| response.rotate_answers、middleware.logging | 更新快照开关或重组 middleware | 不重置轮转游标，不重建插件、日志 subscriber 或 exporter |

Hickory 构造边界见 [native.rs](../../../crates/doggy-dns-plugin/src/builtin/native.rs) 和 [forward.rs](../../../crates/doggy-dns-plugin/src/builtin/forward.rs)。只改 wire TTL 会留下旧的内部缓存期限，因此不把这种操作计为完整的 TTL 更新。native 重建时重读系统 resolver 与 hosts，forward 始终禁用 hosts。

### 4.2 Nacos Naming

配置中心客户端与 DNS 服务发现客户端独立管理。将 [watcher](../../../crates/doggy-dns-nacos/src/watcher.rs) 中的选择策略从 SDK 连接和订阅账本拆出。

| 变更 | 最小动作 | 保留 |
|---|---|---|
| max_ttl | 换合成策略，同步更新 A、AAAA、NS、SOA 和否定 TTL | SDK、订阅、退避状态 |
| nameservers | 只重建受影响 apex 的 NS/SOA 数据 | 命名缓存和全部连接 |
| zones | 重编译最长后缀路由和 apex 数据 | 同一后端直接按服务名复用 |
| authoritative | 换 owner/overlay 响应策略 | 全部后端状态 |
| service_pattern | 预编译并切换过滤器，查询到达 SDK 前检查 | 保留仍匹配的订阅和客户端 |
| server_addr、namespace | 新建命名客户端并隔离账本和退避 | 旧客户端仅供旧请求排空 |
| group | 建立新 group 的查询和订阅账本，退避独立 | 同一 server 与 namespace 可共享 SDK transport，所有调用显式传 group |

过滤范围缩小时，新请求立即遵循新规则。待旧策略使用者退出后异步取消已不需要的订阅。后台注册完成时复核当前需求，避免迟到注册留下永久订阅。快速缩小后恢复时，取消前再次核对持有者，防止取消新一代订阅。SDK 退订失败保留待清理状态并退避重试。不得因只改 TTL 触发重新订阅。

### 4.3 SQL

将 SQL 连接、元数据轮询、路由、原始 snapshot 数据、查询策略和 lazy 缓存分别管理。保留 [SQL 一致性约束](../../architecture.md#lazy-cache-consistency) 和 [数据库写入规则](../../sql-zones.md)。配置版本不代替数据库 serial、epoch 或缓存 revision。

| 变更 | 最小动作 | 既有数据 |
|---|---|---|
| metadata_refresh_interval_secs | 通知现有 poller，按最近一轮结束时刻重算下次唤醒。已到期只唤醒一次 | 保留连接、变更探针、重试退避和进行中的轮次 |
| query_timeout_secs | 下次请求捕获新 deadline，重试不延长原 deadline | 现有 leader 沿用原期限，加入者受自己的剩余时间限制 |
| max_stale_secs | 每个新请求用新上限执行命中和失败后复查 | 不重置 age 或清缓存，已确认故障仍暂停上限 |
| max_inflight_lookups | 按当前 lazy 成员重新算并发份额，原地调整各门 | 不动缓存、epoch、统计和已有 permit |
| cache_size、max_cache_bytes | 对现有 LRU 调整条数或字节上限 | 扩容保留全部；缩容只逐出超额项，保留未完成读的 serial 约束 |
| min_cache_ttl_secs | 更新正答和 referral 的缓存期限策略 | 保留原始 TTL 与写入时间，按新 floor 计算 expiry 和 80% 刷新点。不能用 reload 时间续期 |
| negative_cache_ttl_secs | 更新 lazy、snapshot 与 metadata 合成 SOA 的 cap | 用未裁剪 SOA 重算。无法恢复原始值的旧负项按需失效，包括 ChainedNegative，保留正项 |
| any | 切换 lazy 与 snapshot 的 ANY 展开策略 | 隔离旧 ANY 答案和对应进行中读取，保留其他类型及可共享的名称级 NXDOMAIN |
| authoritative | 只更新未加载 origin 的默认值 | 已加载 zone 仍以数据库列为准 |
| zones | 同源重新枚举，按 origin 比较成员，构建候选路由 | 复用仍在集合内且版本兼容的 handler 与 snapshot。显式移出过滤范围的 origin 停止路由；仍在范围内的数据库删除保持 tombstone |
| max_connections | 若当前 SQLx 池不能在线调整，先建同源新池并验证，再切换连接提供者 | 保留 snapshot、lazy 数据和独立探针；旧连接完成事务后释放 |
| database_url | 新来源独立建立池、探针、元数据和 zone 数据 | 绝不跨来源继承缓存、故障状态、serial 或 tombstone。仅凭 URL 字符串无法判断变更是否只涉及密码 |

**预算细节。** 区分配置调额和成员变化。单纯调额沿用现有每区至少一单位的分配规则，返回实际份额；zone 数量超过预算时允许的总量可大于配置值。成员变化仍执行现有批量 redistribution，包括规定的 lazy 缓存、epoch 和计数重置。删除本身不触发重分配。配置调额与元数据提交按同一成员版本串行计算，不能把旧份额写到新成员集合。

**缩容。** 缓存降低上限后立即禁止增加超额占用，分批按 LRU 回收至新上限。对外同时报告目标和当前占用。沿用 [BoundedCache](../../../crates/doggy-dns-sql/src/lazy/cache.rs) 的 owner 索引、pending read 和 revision 保护，禁止直接截断底层容器。超大条目不挤出其他名称。

**语义变化。** 缓存保存写入时间、原始 TTL 和足够的 SOA 信息；刷新、退役、故障回退及年龄指标使用相同的期限计算。旧请求可以返回已取得的结果。对 ANY 等无法重新解释的值，在命中、singleflight 合并、后台刷新和写回时校验对应策略版本。旧读不能覆盖新语义记录，也不能绕过同名 serial 仲裁。跨版本共享的原始值在读出时使用本请求策略构造响应。无关的类型和 zone 不失效。

**成员与数据源。** 当前 [poller](../../../crates/doggy-dns-sql/src/authority/poll.rs) 在启动时捕获 filter。修改过滤器需要同时切换探针输入并强制完整枚举，不能等待下一次数据库写入。旧轮次发布前复核来源和过滤器版本。在线替换健康来源时，新来源至少完成连接、枚举及目标 snapshot 初建，失败保留旧来源。冷启动继续遵循既有 SQL 启动故障契约。仅改缓存参数不要求数据库在线。

### 4.4 Recursive

按 [RecursiveAuthority](../../../crates/doggy-dns-plugin/src/builtin/recursive/mod.rs) 拆分并发门、执行器、解析器及重建工厂。

| 变更 | 最小动作 |
|---|---|
| max_inflight_lookups | 原地调整门限，继续无队列准入。保留缓存、执行器、根探测状态 |
| worker_threads | 切换 DNS 共享池或新专用池。旧任务在旧池排空。若底层 I/O 绑定原 runtime，连同依赖该 runtime 的 recursor 一起替换，须由跨池测试决定 |
| roots、case_randomization、cache_size、min_ttl、max_ttl | 原子替换 recursor、重建工厂、负 SOA 上限和探测状态；复用未变的执行器与并发门。发布后重新探测根 |

`flush_cache(all)` 必须使用同版本的工厂，不能把旧 roots 重建到新实例。保持 20 秒递归期限，取消后 permit 仍由实际子任务持有。专用 runtime 在管理侧排空和关闭，禁止在 DNS worker 上同步销毁。

### 4.5 可调并发门的行为

SQL 和 recursive 共享行为约束，按各自排队规则实现。状态由目标上限和实际占用构成。缩容不取消任务、不等待归还、不更换一个满额新 Semaphore。以 8 个在途降到 3 为例，直到占用降为 2 才接受下一个请求。扩容及时唤醒合法等待者。SQL 管理刷新只在原 deadline 内等，客户端仍快速失败。取消、超时或 panic 通过 RAII 归还。校验上下限及整数转换，使用 Tokio Semaphore 时不得超过其 MAX_PERMITS。

## 5. Nacos 配置中心与无限期 LKG

### 5.1 启动与恢复

每次重启从指定本地文件读取 Bootstrap。Nacos 是 Runtime 的唯一权威来源，远端主动回滚也照常采用。冷启动优先校验 SDK 返回的文档，即使来自磁盘。连接不可用、超时或文档无效时再校验同源 LKG。运行期间始终保留最近发布的内存版本。

| 结果 | 冷启动 | 在线 |
|---|---|---|
| SDK 返回有效文档 | 使用 SDK 可见版本启动 | 按计划更新或确认未变 |
| 网络、鉴权、权限、证书或明确删除等读取失败/超时 | 允许使用同源且有效的 LKG，无年龄上限；没有有效 LKG 则启动失败 | 保留内存版本，重连后重新拉取 |
| 空内容、超限、语法、环境变量或字段校验失败 | 使用同源且通过校验的 LKG，后续插件构建失败仍终止启动 | 拒绝候选，保留内存版本和 LKG |
| 需要 LKG 但文件缺失、损坏、来源不符或格式不支持 | 启动失败并说明原因 | 不影响正在服务的实例 |

与 Naming 一样默认启用环境变量优先和 SDK 磁盘缓存，启动时先读取再订阅。SDK 快照可能尚未通过应用校验，也可能滞后于远端。读取与订阅共享同一个 ConfigService 和 gRPC 长连接。订阅后 get_config 可以命中 SDK 内存快照，提交前复核仅能发现 SDK 已收到的变更。任何读取失败、超时或文档无效都按同一路径尝试同源 LKG，不按 SDK 错误类别分流。available 表示最近一次 SDK 读取成功，不能据此判断网络连通性。Nacos Naming 的磁盘实例缓存独立于 Config LKG，不能互相替代。LKG 恢复也要启动配置监听和主动重连；远端内容相同时解除降级，不重建插件。

例如本地始终指向来源 S，先运行 V1，再成功应用并持久化 V2。重启时 SDK 返回有效 V3 就用 V3，SDK 超时或 V3 校验失败就用 V2，即使 V2 已存放多年。若改为来源 T，T 超时且没有自己的 LKG，启动失败。未展开原文相同而主机环境变量变化时，有效配置可以变化。LKG 不包含 SQL 数据、证书或环境变量的备份。

### 5.2 写入协议

- 路径为 `<cache_dir>/<source_id>/last-known-good.toml`。对来源类型、Bootstrap 展开环境变量后的 `server_addr` 原始字符串、namespace、group、data_id 做无歧义的长度编码后计算 SHA-256。地址由 SDK 解析，顺序、大小写或空格变化均视作不同来源。有效 namespace 必须显式确定。仅 SDK 读取自身环境覆盖，覆盖值不参与 LKG 标识计算。通过 SDK 覆盖切换集群或租户时，应同步修改 Bootstrap 或切换 cache_dir。若同地址重建集群且沿用所有标识，部署方应切换状态目录。
- 文件开头四行依次为 `format_version`、`source_id`、`applied_at`、`content_hash` 属性，随后一行 `---` 作为分隔符，剩余字节原样保存未展开的 TOML，包括注释、换行和环境变量占位符。恢复时先校验来源和原文摘要，再按正常流程加载 TOML。校验内容摘要只能检测损坏。按可能含明文密钥处理，Unix 目录 0700、文件 0600，拒绝跟随不可信符号链接。每个实例独占可写状态目录，容器重建要保留该卷。
- 仅在远端配置成功启动并完成监听绑定，或在线提交成功后写入。基于 LKG 启动不能刷新原成功时间。临时覆盖不得写入。就绪探测和上游实际健康度独立报告。
- 专用单写者在目标目录创建唯一临时文件，写入并同步文件，原子 rename 覆盖后同步父目录。按接受顺序串行化，待写任务只保留最新成功版本，包括语义相同而原文不同的版本。失败重试不能覆盖新版本。
- 写入失败保留已发布版本，报告 `persisted=false` 和失败原因，后台退避重试。关闭时限时等待最新写入。发布到落盘之间若崩溃且重启时远端不可达，只能恢复最后成功落盘的版本。首次没有成功落盘则无法离线启动。
- 无限期回退意味着隔离节点可能继续使用之前的 ACL、路由和插件配置。读取失败或文档无效都触发回退，离线或配置被删除的节点在本地 LKG 有效时仍会继续使用旧配置。紧急撤销时需同时处理这些节点的状态卷和访问权限。

## 6. ACL、RRL、Views 与 XDP

### 6.1 基线与临时覆盖

`set_acl`、`set_rrl` 和 `set_log_level` 保留进程内覆盖。reload 更新配置基线，已设置的覆盖继续生效。reset 分别恢复最新 ACL/RRL 基线或启动时的日志过滤配置。重启清除覆盖。即使某项被覆盖，新的基线也必须通过校验。候选构建期间发生 MCP 写操作时，提交前在同一写者下重新计算有效策略，禁止旧候选恢复已撤销的覆盖。

将编译后的 ACL/RRL 策略与共享计数、限流表和内核同步句柄拆开。请求固定有效策略，动态余额仍按实际扣费时刻处理。仅改插件时不重置限流状态。RRL 持续启用的预算沿用余额，新启用预算从满额开始；前缀长度变化隔离对应地址族的旧桶，旧请求不能重新污染新桶。内核继续遵循已有 per-CPU 预算与重置规则。

### 6.2 Views 的更新范围

- 仅改 `match_clients` 时，重编译源地址匹配结构，保留稳定 view ID 和 SQL 数据。保持 IPv4-mapped 归一化、最长前缀优先和 default 回退。
- 增删或改名改变可见行集合。先按新 catalog 准备受影响 SQL snapshot 和 delegation 索引。可复用已验证未变的默认数据和其他 view 分区。无法证明分区独立时重建该 zone 的 snapshot。新声明 view 可能已有数据库行，不能依赖 serial 增长才加载。旧 SQL 任务不得向新 catalog 发布结果。
- 维持 [稳定 ID 规则](../../views.md)。校验当前及历史上仍可能留在 pinned map 中的 ID 与名称映射。使用按 pin 路径及 ABI 绑定的持久化 ID 登记，先持久化保留新映射，再允许内核使用。登记缺失且已有缓存无法证明归属时，阻止不安全的 view 变更，要求显式迁移或清表。删除再添加同名 view 视作同一缓存身份，需要立即换数据时由管理员清理。

### 6.3 内核发布与缓存收敛

普通插件变更无需内核同步。有效 ACL、RRL 或 view 映射变化时，由同一写者协调内核与用户态。先启用覆盖受影响流量的旁路，确保包在内核 ACL、缓存和 RRL 决策前转到用户态。复用已有旁路能力，若不足以覆盖 view 切换需先补齐并用 Linux 验证。

1. 初始旁路写失败时拒绝整份 reload，原用户态和内核策略保持有效。
2. 旁路成功后发布完整用户态快照。按该版本重建受影响的内核策略和 LPM 表，全部成功后才解除旁路。
3. 更新或解除旁路失败时继续走用户态，记录 `kernel_pending` 并重试最新有效版本。与 MCP 更新串行，旧重试不能解除新版本旁路。已发布的配置仍可写入 LKG。
4. 在旁路期间已开始的请求可按原版本完成。若平台缺少必要能力，相关字段的计划返回不支持，禁止半切换。

**答案缓存例外。** reload 不 purge、不阻止旧请求按原有规则回填、不改变 pinned map 格式。旧上游、已移除插件或此前策略产生的答案仍可能被命中。到期时间从实际写入算，stale 模式在连续刷新失败时可能无限延长。配置或 LKG 的版本不能证明某条 XDP 答案的版本。需要立即收敛时，运维应等待旧请求排空后显式执行 `flush_cache`，考虑 plain、EDNS 和所有 view。这个例外不允许绕过当前 ACL 或跨 view 命中。详见 [XDP 生命周期](../../xdp.md)。

## 7. 控制面、状态与资源回收

- 新增 `reload_config(dry_run, expected_generation?)`。只触发当前来源读取，不接受任意文件路径、URL 或 TOML。dry-run 读取、解析、验证和列出字段计划，不建立候选插件连接、不改内核、不写 LKG。返回插件名、变化路径、资源操作、缓存影响及重启原因。它不能保证后端构建成功。expected_generation 在提交前复查，只约束当前运行版本。
- `get_reload_status` 和 `/readyz` 报告 source、loaded_from、generation、last_result、last_remote_success、last_applied、in_progress、persisted、kernel_pending、覆盖字段和最近脱敏错误。保留 `/readyz` HTTP 200。管理写操作仍限于鉴权的 MCP，禁止把原文、凭据或连接串暴露在公开报告中。
- `get_config` 返回当前已接受的 Bootstrap 与 Runtime 原文经过规范化和脱敏的分段结果，另列有效覆盖。禁止用重新读取磁盘或刚被拒绝的远端内容替代。generation 从每次进程启动的 1 开始，每次有效发布递增；无变化、失败、dry-run、LKG 重试不递增。覆盖变更与基线变更共享同一版本序列。
- 建议新增 `dns.config.reload`、`dns.config.reload.duration`、`dns.config.generation`、`dns.config.remote.available`、`dns.config.lkg.active`、`dns.config.lkg.age`、`dns.config.lkg.persist_failures`。结果枚举限定为 applied、unchanged、rejected、failed、restart_required、superseded。禁止将版本、路径、摘要、错误文本或服务名作为 label。
- 每个可独立复用的后台资源有唯一负责人。候选取消只释放新建部分。发布后停止退役资源接收新工作，旧查询、refresh 和必要子任务持有其使用的句柄。不要因旧快照退出而取消仍被新快照共享的 poller。清理长期任务、SDK listener、递归探测、连接池和专用 runtime，避免任务强引用环。限制同时排空的重资源版本数，超限时合并新通知并等待回收，DNS 不等待。
- SIGTERM 先停止新 reload，取消未提交候选，再按现有超时排空 DNS、后台任务及最后一次持久化。提交与 shutdown 串行，禁止关闭后重新激活候选。

## 8. 实现顺序与验收

| 阶段 | 范围 | 必须验证 |
|---|---|---|
| 1 | basic 拆分类型、来源解析、插件身份与纯差异计划 | 每个字段单独变化有动作。新增字段必须显式分类。测试默认值、环境变量、重复名称、混合冷/热字段、顺序和失败脱敏 |
| 2 | 应用层统一快照、资源所有权及 Local 触发 | 用屏障挂起旧请求，切换链后校验 RA、view、前后钩子和新请求。覆盖同一 TCP 连接、并发 flush、失败候选零副作用 |
| 3 | 通用路由、Nacos Naming、native、forward 和 recursive 按 §4 拆分 | 断言 Arc 身份和构造次数。TTL 不重连 Nacos，过滤竞态不漏订阅，forward 只换自身，递归 clear_all 使用新工厂，8→3→8 无超发 |
| 4 | SQL 参数与成员变更 | 暂停 Tokio 时间测试调频、超时、TTL、stale；缩容叠加乱序读、ANY 旧回填、同 serial 新 view、轮询与 filter 竞争。SQLite 及 PostgreSQL/MySQL 实库分别验证 |
| 5 | Nacos 来源与持久化 | 假源与真实 Nacos 覆盖首次订阅空窗、重复通知、慢 V2 被 V3 替代、远程回滚、断网重启、多年 LKG、来源切换、非法文档、写满磁盘和 rename 前后崩溃 |
| 6 | 策略、Views 与内核同步 | 覆盖 MCP 写入与 reload 交错、reset、旁路每一步失败与重试。Linux 实测 ACL、RRL、IPv4/IPv6 view、pinned map 重启、旧答案 TTL 与 stale 重放 |

以上按可独立评审的变更拆分。各阶段尚不支持的字段明确拒绝整份在线变更。落地时按 [开发指南](../../development.md) 跑 workspace 测试、feature 组合、clippy 和 fmt。用相同 runner 对比 1–4 worker 的正常查询、纯配置重排、连续调额和昂贵候选构建期间的 QPS、P99、分配次数及 RSS。连续执行至少 100 次成功与失败交替的切换，排空后检查连接数、任务、线程、文件描述符和订阅数量回到预期基线。

评审时至少追踪以下三个端到端结果。

1. **调参成功。** 同一 SQL 插件将超时从 3 秒调到 1 秒、降低并发并增加缓存容量。新查询使用新期限，旧请求按原期限完成，连接池、snapshot、缓存内容、epoch、计数和轮询任务均保留。
2. **整份失败。** 同一候选还更换了递归 roots，文件无有效地址。SQL 门限、缓存容量、ACL、版本、内核状态与 LKG 全部保持原值。
3. **重启恢复。** Nacos 成功发布 V2，确认落盘后停机并断开配置中心。原启动文件恢复 V2。远端恢复且内容回滚至 V1 后应用 V1，更新 LKG。XDP 已有答案仍按原有规则收敛。

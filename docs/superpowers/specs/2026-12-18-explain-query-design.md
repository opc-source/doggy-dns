# DNS 查询诊断 `explain_query` 设计

日期：2026-12-18
状态：已实现（2026-12-31 代码已合入；以 docs/contracts 为准）
关联：`crates/doggy-dns-control/README.md`、`docs/views.md`、`docs/sql-zones.md`、`docs/xdp.md`、`AGENTS.md`

## 1. 目标

1. 在现有 MCP 控制面新增 `explain_query` 工具，对一次假想 DNS 查询给出诊断：
   View、ACL、XDP 是否启用、链上命中的插件/zone、SQL 模式与缓存状态、
   SOA serial、剩余 TTL、结果与 AA/RA。
2. 默认采用**只读诊断**：不访问数据库或上游、不写缓存/XDP、不改 LRU 顺序、
   不增加 ACL/RRL/SQL/XDP 计数。
3. 显式 `resolve = true` 时才执行一次真实解析，复用现有管理解析路径，并单独
   返回实际解析结果。
4. 返回嵌套 JSON：公共信息在外层，各插件类型的差异化结果放在对应 `kind`
   的子对象里。
5. 仅 SQL 插件（lazy / snapshot）提供完整缓存与结果诊断；其他插件只提供路由
   信息并明确标注不可检视。

## 2. 非目标

- 不读 XDP 内核 map（只返回 `xdp.enabled`），避免 LRU 顺序变化及跨平台差异。
- 不诊断 RRL 桶状态，也不在只读模式下路由经中间件（`before_request` /
  `after_request` 不执行）。
- 不为 native / forward / recursive / nacos 增加缓存自省接口或自维护索引。
- 不提供多次解析、批处理或模拟不同 EDNS/协议参数；输入等价于 IN 类 QUERY。
- 不改变 `flush_cache`、`get_runtime_status` 等既有工具的行为或字段。

## 3. 已确认决策

| 决策点 | 结论 |
|---|---|
| 只读边界 | 默认只读；`resolve = true` 才解析 |
| resolve 语义 | 复用 `flush_cache refresh` 的内部解析路径，绕过 ACL/RRL，正常回填缓存/XDP |
| 输出粒度 | 单命中摘要，不列出未命中/被跳过的插件链 |
| XDP | 只给 `xdp.enabled`，不读内核 map |
| 插件覆盖 | SQL 完整支持；其他插件给路由 + `cache_inspectable = false` |
| 输出格式 | 嵌套 JSON，snake_case，按插件 `kind` 区分 variant |

## 4. 输入契约

```json
{
  "name": "api.example.com.",
  "type": "A",
  "client_ip": "10.0.1.20",
  "resolve": false
}
```

- `name`、`type`、`client_ip` 必填；`resolve` 可选，默认 `false`。
- `deny_unknown_fields`：拼写错误的键返回 `invalid_params`。
- 名称解析与规范化沿用 `flush_cache`：非空、FQDN、大小写不敏感匹配；输出为
  规范化 FQDN。
- 类型用 hickory `RecordType` 解析；诊断只建模 IN 类 QUERY，`AXFR` / `IXFR`
  返回 `invalid_params`。
- `client_ip` 解析为 `IpAddr` 并按 `normalize_ip` 归一化 IPv4-mapped 地址；
  非法地址返回 `invalid_params`。
- 不提供 `view` 覆盖参数：视图只由 `client_ip` 经 `ViewCatalog::select` 选出，
  与真实分发一致。

## 5. 输出契约（嵌套 JSON）

顶层结构：

```json
{
  "query": { "name": "api.example.com.", "type": "A", "client_ip": "10.0.1.20" },
  "view": "internal",
  "acl": { "decision": "allow", "action": null },
  "xdp": { "enabled": true },
  "route": { "...": "..." },
  "resolution": null,
  "reason": null
}
```

- `view`：选中的视图名（未命中为 `default`）。
- `acl.decision`：`allow` 或 `deny`。
- `acl.action`：拒绝时为 `refuse` 或 `drop`；允许时为 `null`。
- `xdp.enabled`：启动时 XDP 快路径是否启用；不读取内核 map。
- `route`：首个匹配条目的只读诊断；ACL 拒绝或没有条目匹配时为 `null`。
- `resolution`：`resolve = true` 时的实际解析结果；否则 `null`。
- `reason`：顶层无法归类为 `null` 字段的原因说明，如
  `no_matching_plugin`、`zone_not_loaded`、`zone_tombstoned`（被删除的 zone
  与因 signed 行被拒绝的 zone 共用 `blocked`，均报告该原因）、
  `zone_set_unknown`、`cache_miss`、`cache_stale`、`overlay_negative_skip`、
  `lookup_error`；没有时为 `null`。ACL 拒绝时顶层 `reason` 为 `null`。
  `plugin_not_inspectable` 只出现在非 SQL `route.<kind>.reason` 中，不提升到顶层。

### 5.1 `route` 公共字段

```json
{
  "plugin": "sql[0]",
  "kind": "sql",
  "matched_zone": "example.com.",
  "authoritative": true,
  "sql": { "...": "..." }
}
```

- `plugin`：链条目标签，与 `list_plugins` / `flush_cache` 的标签规则一致
  （`sql[0]`、`forward[1][8.8.8.8:53]` 等）。
- `kind`：`sql` / `native` / `forward` / `recursive` / `nacos`。
- `matched_zone`：命中的 zone origin；resolver 空 `zones` 过滤时为 `null`。
- `authoritative`：该条目的权威模式；SQL 未加载时用插件默认值，无法判断时为
  `null`。
- 差异化负载：键名与 `kind` 相同（`sql` / `native` / `forward` /
  `recursive` / `nacos`），只包含该插件能提供的字段。

### 5.2 `sql` 负载

```json
"sql": {
  "mode": "lazy",
  "cache": { "state": "hit", "remaining_ttl_secs": 25 },
  "soa_serial": 2026121801,
  "result": { "status": "NOERROR", "aa": 1, "ra": 0 }
}
```

- `mode`：`lazy` / `snapshot`；未加载或 zone 集合未知时为 `null`。
- `cache`：
  - lazy 且存在当前 epoch/view 缓存条目：`{"state":"hit","remaining_ttl_secs":N}`
    或 `{"state":"stale","remaining_ttl_secs":null}`。
  - lazy 无条目：`{"state":"miss","remaining_ttl_secs":null}`。
  - snapshot：`null`（无常驻响应缓存）。
- `soa_serial`：当前 zone 元数据 serial；不可得为 `null`。
- `result`：仅当能从只读状态确定时填充（lazy fresh hit、snapshot 内存查询）；
  否则为 `null`。
  - `status` 沿用 `flush_cache refresh` 约定：`NOERROR`、`NODATA`、`NXDOMAIN`、
    `SERVFAIL`、`REFUSED` 等。
  - `aa` / `ra` 为 0/1，按 `AuthorityResponse` 变体语义：authoritative owner
    为 AA=1/RA=0；overlay 正答为 AA=0/RA=1；referral 为 AA=0/RA=0。
- lazy `stale` / `miss` 时 `result = null`，顶层 `reason` 分别为 `cache_stale` /
  `cache_miss`；`remaining_ttl_secs` 仅在 `hit` 时给出（向下取整秒）。
- overlay zone（`authoritative = false`）在只读路径得到的否定或空结果会被运行时
  交给后续插件，因此 `result = null`，顶层 `reason = "overlay_negative_skip"`；
  正答与 referral 仍按 AA/RA 规则填充。
- SQL 未加载（tombstone 或数据库尚未应答）：`mode/cache/soa_serial/result`
  均为 `null`，`reason` 为 `zone_not_loaded` 或 `zone_tombstoned`。
- filterless SQL 插件在首次成功枚举前 `set_known = false`：`matched_zone` 为
  `null`，`reason = "zone_set_unknown"`，继续如实报告已确定的路由信息。
- snapshot 读内存在查询失败（如上限或循环保护）：`result = null`，
  `reason = "lookup_error"`。
- lazy 在 delegation cut 上请求 DS 且缓存未命中时可从元数据合成 NODATA：
  `cache = {state:"miss"}` 但 `result` 仍可填充（`NODATA`，AA/RA 按 owner 模式）。
- lazy cache 使用**不提升 LRU** 的 peek；snapshot 直接读已发布快照，不经过会
  递增 `lookups` 的 handler 入口。

### 5.3 非 SQL 负载

以 `forward` 为例：

```json
"forward": {
  "cache_inspectable": false,
  "reason": "plugin_not_inspectable"
}
```

`native` / `recursive` / `nacos` 使用各自同名键，字段相同：不推导缓存状态、
TTL、serial 或结果；`result` 只能来自 `resolve = true`。

resolver 的 `zones` 为空（匹配所有名字）时 `matched_zone = null`；非空时取
`ZoneSet::longest_match`。SQL 插件的 `zones` 只作行过滤器，成员关系与最长后缀
仍由数据库 `zones` 表（含 tombstone）决定。

### 5.4 ACL 拒绝短路

```json
{
  "query": { "name": "api.example.com.", "type": "A", "client_ip": "203.0.113.9" },
  "view": "default",
  "acl": { "decision": "deny", "action": "refuse" },
  "xdp": { "enabled": true },
  "route": null,
  "resolution": null,
  "reason": null
}
```

- 使用不递增 `denied` / `dropped` 的只读 ACL 判定。
- 只读模式下拒绝即短路：不再计算插件与缓存，`action = "drop"` 表示真实请求会被静默丢弃。
- `resolve = true` 时仍按管理解析路径绕过 ACL/RRL 执行解析并填充 `resolution`，`route` 保持 `null`。

### 5.5 `resolution`（`resolve = true`）

```json
"resolution": {
  "status": "NOERROR",
  "aa": 1,
  "ra": 0,
  "answered_by": "sql[0]",
  "answers": 1
}
```

- `status` 同上（`NODATA` 用于 NOERROR 且无应答）。
- `answered_by`：真实应答的链条目标签；全链 Skip 时为 `null`。
- `answers`：应答区记录数。
- `route` 仍保留解析前的只读探测结果，二者不混用；解析失败（如 `SERVFAIL`）
  作为 `resolution.status` 返回，不让整个工具调用失败。
- `AXFR` / `IXFR` 在参数校验阶段已被拒绝，不进入解析路径。

## 6. 行为语义

### 6.1 只读诊断（`resolve = false`）

1. 归一化 `name`、`type`、`client_ip`。
2. 用 `ViewCatalog::select(client_ip)` 选视图（与真实分发同一份目录）。
3. 读取 ACL 只读判定；deny 则按 5.4 短路。
4. 按 `plugins` 顺序遍历已启用链条目，做静态 zone 匹配：
   - ZoneScoped 条目按 `zones` 后缀过滤；resolver 空 `zones` 匹配所有名字。
   - SQL 由 `SqlAuthority` 的路由规则（最长 served suffix / `set_known`）决定。
   - Nacos 按自身 zones 最长后缀匹配。
   - 首个匹配条目作为 `route` 返回，不模拟 overlay / resolver negative 跳转。
5. SQL 命中时调用其只读 explain 探针填充 `sql` 负载；其他插件填路由与
   `plugin_not_inspectable`。
6. 没有任何条目匹配：`route = null`，`reason = "no_matching_plugin"`。

只读保证：

- 不经过中间件、不调用 `AuthorityHandler::lookup`、不产生请求 span/指标。
- ACL 判定不递增 `denied`/`dropped`；RRL 完全不参与；SQL lazy 不递增
  hits/misses/stale_hits 等计数、不占 in-flight permit、不触发后台刷新；snapshot
  不递增 `lookups` / `lookup_failures`。
- SQL lazy 使用 `BoundedCache::peek`（不提升 LRU）；`stale` 判定不依赖是否会
  spawn 刷新。
- 不读 XDP map，不写缓存，不访问数据库或上游。

### 6.2 主动解析（`resolve = true`）

- 复用 `resolve_in_process` + `doggy_dns_sql::refresh_lookup` 管理路径
  （与 `flush_cache refresh` 的解析语义一致）：
  - 绕过 ACL 与 RRL（`client_traffic = false`），不改 ACL/RRL 计数与限流桶；
  - 使用第 2 步按 `client_ip` 选出的 view id 覆盖合成请求的视图；
  - 走完整中间件与权威链；SQL lazy 强制刷新，不命中旧缓存、不用 stale 回退；
  - 成功结果按正常路径回填插件缓存，并可能写入可缓存的普通 XDP 条目；
  - 不执行 `flush_cache clear` 式的 native/forward 预清理。
- 捕获实际响应的 rcode、AA/RA、应答记录数与应答链条目标签，填入
  `resolution`。
- 即使只读探测显示 cache hit，`resolve = true` 仍执行解析（`route` 反映解析前
  状态）。

## 7. 架构与组件

```text
MCP /mcp
  └─ explain_query (doggy-dns-control::server)
       └─ ExplainAdmin trait (doggy-dns-control::explain_control)
            └─ src/explain_admin.rs 适配器（二进制）
                 └─ DoggyDnsHandler::explain_query (doggy-dns-core)
                      ├─ ViewCatalog::select
                      ├─ Acl 只读判定（新增不计数方法）
                      ├─ AuthorityChain 只读路由遍历
                      │    └─ AuthorityHandler::explain（doggy-dns-plugin）
                      │         ├─ SqlAuthority → Inner → lazy/snapshot 探针
                      │         ├─ NacosAuthority / ZoneAuthority 路由信息
                      │         └─ ZoneScopedAuthority 过滤转发
                      └─ resolve_in_process + refresh_lookup（resolve=true）
```

- `doggy-dns-control` 不依赖 core/plugin/sql：`explain_control` 定义输入/输出
  serde 结构与 `ExplainAdmin` trait；`McpState` 新增该字段，`server.rs` 注册
  `explain_query` 工具。工具声明 `read_only_hint = false`、
  `destructive_hint = false`、`idempotent_hint = true`，因为 `resolve = true`
  可回填缓存。
- `doggy-dns-plugin` 在 `AuthorityHandler` 增加只读 explain 方法及中性结果
  结构（`matched_zone`、`authoritative`、可选 SQL 细节 / 不可检视原因）；
  默认不声明匹配，`ZoneAuthority`（resolver）声明匹配全部并由外层 scope 过滤，
  `NacosAuthority`、`SqlAuthority` 各自实现路由，`ZoneScopedAuthority` 先做
  `ZoneSet::contains` 再转发并补 `matched_zone`。
- `doggy-dns-core` 的 `DoggyDnsHandler` 组合视图、ACL、链探测与
  `xdp_enabled`，并新增解析结果捕获（rcode、AA/RA、答案数、`answered_by`）；
  `flush_cache` 忽略新增字段，行为不变。
- `doggy-dns-sql`：
  - `SqlAuthority`/`Inner` 暴露只读 explain：检查 `set_known`、`owner(name)`、
    loaded handler / tombstone，返回路由与细节。
  - `LazyZoneHandler` 复用 `route` 只读计算缓存 key（含 delegation/cut 与 view），
    用 `BoundedCache::peek` 读取当前 epoch 条目，不触碰统计与刷新。
  - `SnapshotZoneHandler` 通过 `ZoneSnapshot::answer` 直接读已发布快照，不经过
    `lookup` 计数入口。
- 二进制新增 `src/explain_admin.rs` 实现 `ExplainAdmin`，在 `control_plane.rs`
  注入 `McpState`；`src/main.rs` 将 handler/views/acl 等传入。
- 需要更新控制面测试夹具（`FakeCaches` 同类）以提供新的 `ExplainAdmin`。

## 8. 错误处理

- 非法参数（空/无法解析的 name、type、client_ip、未知字段、非布尔 resolve）：
  `invalid_params`，不产生任何状态变化。
- SQL 缓存未命中/过期/未加载/未知集合、非 SQL 插件：均不是工具错误，通过
  `null` 字段 + `reason` 表达。
- `resolve = true` 的解析失败（上游/数据库/超时等）作为 `resolution.status`
  （如 `SERVFAIL`）返回，不使工具调用失败；与 `flush_cache refresh` 的逐项结果
  一致。
- 内部探针异常（如 SQL snapshot 查询上限错误）不影响整个调用，降级为
  `result = null` + `reason = "lookup_error"`。

## 9. 测试

- 控制面参数校验：缺必填字段、未知字段、非法 IP/name/type、`resolve` 默认
  `false`；工具声明与 JSON 形状（各 kind variant、ACL 拒绝、`resolution`）。
- core：按 `client_ip` 选 view、ACL 只读判定不增计数、XDP 仅报启用状态、
  无匹配条目 reason、`resolve = true` 捕获状态/AA/RA/answered_by 且不改 ACL/RRL。
- SQL lazy：hit/stale/miss 的字段与 `remaining_ttl_secs`；explain 前后
  hits/misses/stale_hits/in_flight 与 LRU 顺序不变；视图隔离；delegation/cut
  路由与真实 lookup 一致；tombstone/unloaded/`set_known=false`；overlay 的
  AA/RA。
- SQL snapshot：只读结果与真实 lookup 一致，`lookups`/`lookup_failures`
  不递增；`mode = snapshot`、`cache = null`。
- 非 SQL 插件：forward/native/recursive/nacos 返回路由与
  `cache_inspectable = false`；空 zones resolver 的 `matched_zone = null`。
- `resolve = true`：回填 lazy 缓存并返回实际结果；绕过 ACL 拒绝视图仍可解析；
  结果出现在 `resolution` 且 `route` 保持解析前状态。

## 10. 文档与契约更新

- `crates/doggy-dns-control/README.md`：新增 `explain_query` 章节（输入、嵌套
  输出、各 kind variant、只读保证、`resolve` 警告、ACL 拒绝语义），并在
  Contract Stability 与 Mutating Surface 中登记字段和 hint 变化。
- `AGENTS.md` Control and observability 增加 `explain_query` 契约要点。
- `docs/sql-zones.md` / `docs/views.md` / `docs/xdp.md` 按需补充交叉引用
  （视图选择、SQL 缓存字段、XDP 只报启用状态）。
- 行为变化同步更新回归测试与上述契约/文档。

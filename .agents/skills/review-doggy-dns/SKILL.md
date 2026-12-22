---
name: review-doggy-dns
description: 按 doggy-dns 工程口味评审 diff/PR、重构与性能优化：热路径开销、代码精简、抽象/crate 边界、docs/注释去冗余，以及 macOS 本地测试（含 Podman Linux 容器内的 XDP 内核与 verifier 测试，Docker 兜底）。
---

# doggy-dns Review

## 原则

- `AGENTS.md` 索引的 Behavior Contract（正文在 `docs/contracts/*.md`）优先；行为变化必须同时更新 pinning test 和对应 docs。
- 一次只改一类：正确性 → 性能 → 精简/抽象 → 文档；不顺手重构无关代码。
- 有证据再下结论：性能用 bench/e2e 或机制说明；契约看测试；Linux-only 结论用 Linux 验证。
- 路径会漂移：按 crate/模块/概念定位，动手前用 `rg`/`Explore` 查当前路径。
- 能删就删；注释只写 WHY；docs 不重复 `AGENTS.md`/`docs/contracts`/`docs/development.md`。

## 评审与输出

1. 定位契约：按 `AGENTS.md` 索引读 `docs/contracts/*.md` 对应小节和 `docs/*.md` 机制说明。
2. 行为变了但 pinning test 没变 = P1。
3. 依次审：正确性/资源安全、热路径性能、精简/抽象、docs/注释。
4. 只列 findings，按 P0-P3 排序；每条 `path:line` + 影响 + 最小修复。
   P0 正确性/安全；P1 契约/热路径回归/feature gate；P2 精简/抽象收益；P3 文档冗余。
5. 没有 finding 写 "No findings"，不要凑 nit。性能建议给机制或测量命令；重构建议指出重复语义或边界违规，否则降为 follow-up。

## 性能

- 热路径避免每请求 `format!`/`to_string`/`Vec` 增长/重复 `collect`/深拷贝；优先借用、`Cow`、复用缓冲。
- 不在 `.await` 前后持有 `DashMap` guard/锁；不阻塞 DNS worker（DB/文件/CPU 用 `spawn_blocking`）。
- 遵守 `.clippy.toml`；日志/指标不新增无界 label；新增依赖要有理由。
- 按 crate 看：
  - `doggy-dns-core` handler/dispatch/response：重复解析、`Response` clone、wire 拷贝。
  - `doggy-dns-plugin` chain/resolver：保持 first-Break/first-Continue，避免每查询重建 zone 匹配。
  - `doggy-dns-sql` lazy/snapshot：查询次数、N+1、缓存键、快照内存；上限见 `docs/contracts/sql-zones.md`。
  - `doggy-dns-xdp` 与 eBPF：map 容量/per-CPU/key 打包/pinned map；eBPF 无堆分配、循环有界、栈 <512B；改 key/flags/layout 必须 bump `CACHE_FORMAT_VERSION`。
- 用 release profile 测；criterion 只做同一 runner 的 base-vs-PR；微观 bench 变快不等于 e2e 变快。

## 精简与抽象

- 先删死代码、无用配置、单实现抽象、兼容 shim、过时注释。
- 复用 `AuthorityResponse` 的 AA/RA、`ZoneAuthority`/`ZoneAuthority::in_zones`；不要在 handler 手写。
- 合并分支前确认契约是否区分 owner/overlay、negative Break/Skip、referral 形状。
- 守住 crate 边界：`basic` 放配置模型/加载/校验/派生配置；`plugin` 是 leaf；`core` 是 server/handler；root 只做 wiring。
- 只在重复语义或边界违规时抽象；一个实现不造 trait/generic；热路径优先静态分发。
- 新 authority kind 走现有接口，补 `validate_config()`、contract bullet、测试、docs。
- 改 trait/枚举签名检查所有实现和 benches；`cargo clippy --all-features --all-targets` 必须过。

## docs 与注释

- `AGENTS.md` 是契约索引，`docs/contracts/*.md` 是契约正文，`docs/development.md` 是命令/CI 权威，`docs/*.md` 是机制/字段；改对应小节并链接，不复制大段。
- 行为变化三件套：contract bullet + pinning test + docs；行为不变不改契约文本。
- 注释只写非显而易见的 WHY；删陈旧注释，不写 "what"/任务号/PR 号。
- 语言跟随文件：面向用户的 `docs/*.md` 用英文；`docs/superpowers/specs/`、`plans/` 中英混合，新写优先中文，修改跟随原文件。

## 本地测试（macOS）

### XDP 内核验证先检查 Linux 容器

**macOS 可以通过 Podman Machine 的 Linux 内核运行 XDP 集成测试。** 宿主 Cargo 跳过 eBPF 编译或生成 stub 时，继续检查容器。不能仅凭 `uname` 返回 Darwin 就跳过内核验证。

1. 执行 `command -v podman`、`podman machine list` 和 `podman images`。必要时启动已有 machine，优先复用合适的本地镜像（例如 `localhost/xdp-gcc:snap`）。Podman 不可用时检查 Docker。
2. 按 [开发指南](../../../docs/development.md#xdp-kernel-tests-from-macos) 在独立网络命名空间的临时 Linux 容器中测试当前改动。确认有 BPF 和网络管理权限、可写 bpffs、`lo`、nightly、rust-src 和 bpf-linker。检查实际嵌入的 ELF，排除占位文件和旧产物。
3. 分别运行常规测试和四组 `--ignored` 内核测试（integration、ACL、purge、refresh write）。核对各组实际通过数，结束后清理临时容器。报告区分 macOS 宿主、Linux VM 内核和物理网卡。容器受限时说明具体阻塞，并检查对应提交的 Linux CI。

### 常规检查

基线按改动范围取用：

```bash
cargo fmt --all -- --check
cargo clippy --all-features --all-targets -- -D warnings
cargo test -p <crate>
cargo test --workspace
cargo bench --no-run --workspace
```

- 容器优先 podman：`command -v podman`，`podman machine list`，必要时 `podman machine start`；不可用再用 docker。
- SQL/Nacos 直接起容器，cargo 在宿主跑；测试命令以 `docs/development.md` 为准：

```bash
podman run -d --name doggy-sql-pg -e POSTGRES_USER=doggy \
  -e POSTGRES_PASSWORD=doggy -e POSTGRES_DB=doggy -p 5432:5432 postgres:15
podman run -d --name doggy-sql-mysql -e MYSQL_ROOT_PASSWORD=doggy \
  -p 3306:3306 mysql:8.4
podman run -d --name doggy-nacos -e MODE=standalone \
  -e JVM_XMS=384m -e JVM_XMX=512m -p 8848:8848 -p 9848:9848 \
  docker.m.daocloud.io/nacos/nacos-server:v2.5.4
```

- 对应 env：`DOGGY_TEST_PG_URL`、`DOGGY_TEST_MYSQL_URL`、`DOGGY_NACOS_ADDR`；跑完 `podman rm -f doggy-sql-pg doggy-sql-mysql doggy-nacos`。
- 镜像 smoke 加 `--runtime podman`，命令见 `docs/development.md`。
- views e2e 需回环别名 `sudo ifconfig lo0 alias 127.0.1.2 up`、`127.0.1.3`，前缀视图见 `docs/development.md`；native/recursive e2e 依赖真实网络；dnsperf 不在 PATH 时 `brew install dnsperf`。

# PostgreSQL 迁移记录（SurrealDB → PostgreSQL 18）

> **状态（2026-12-10）：已正式切换，线上跑 PostgreSQL。** 05:39 UTC 停掉 SurrealDB 版
> 网关，最终搬运 12604 行、17 张表逐行对账一致、6 项关键合计完全相等，换上 PostgreSQL 版
> 二进制后用真实账号经 3000 端口发了一条对话（HTTP 200，`request_logs` 里能看到这一次、
> 扣费 1685 微元），端到端确认通过。验收后按用户要求删掉了旧二进制、旧 `.env` 备份和
> SurrealDB 里的 `aikun` 命名空间（删之前留了整库导出），回滚路径不再存在，见第七节。
>
> 本文由迁移前的计划稿改写而来，记录**实际落地**的设计。与原计划不一致的地方集中在
> 第八节。

## 一、目标与边界

**目标**

* 运行库从 SurrealDB 换成 PostgreSQL 18。管理面 API、`/v1` 代理面、计费口径、密文格式
  全部不变，对调用方是零感知的替换。
* 存量数据从 SurrealDB 搬到 PostgreSQL，逐表、逐行、逐字段对账。
* 顺带解决 SurrealDB 实现的三个结构性问题（第二节）。

**不做的事**

* 不改任何对外契约：`openapi.yaml` 与生成物不动，管理面 API 的路径 / 状态码 / 信封不变。
* 不重新设计领域模型。表与旧库一一对应，能力 trait（`IdentityStore` / `ChannelStore` /
  `BillingStore`）的签名不动，换的只是实现；二进制里原先绕过 trait 直接查 `setting` 表的
  三处，收成了 `get_setting` / `set_setting` 两个方法。
* 不做高可用、读写分离、分库分表。单实例、单库。

## 二、迁移前的三个结构性问题

这三条不是迁移才出现的，但换数据库会直接改变它们的行为，所以当成设计目标来处理。

1. **全进程一条连接。** 旧的 `SurrealHandle` 只有一个连接，所有查询在同一条 WebSocket 上
   排队。现在是连接池（`deadpool-postgres`），默认 16 条，`AIKUN_DB_POOL_SIZE` 可调。
2. **「先查后写」靠单连接隐式串行。** 连接池一上来，这种串行就没了。对策是逐个写路径
   过一遍：能改成唯一约束 / 条件更新的都改了，旧实现里与并发相关的用例在新后端上重新
   跑绿。
3. **两套时钟。** 写入的时间戳来自应用进程，过期判断和 `created_at` 默认值却用数据库的
   `time::now()`；数据库主机时钟一旦不准，过期判断就错位。现在只有**一套时钟**：SQL 里
   不出现 `now()` / `CURRENT_TIMESTAMP`，时间全部作为参数绑定。

另外，旧的计费事务是「一条 `query` 里塞 `BEGIN … COMMIT`，再按**语句序号**取结果」，序号
错一位就取到别的结果。现在是连接上的显式事务（4.3 节）。

## 三、红线与验证方式

| # | 红线 | 怎么落实的 | 怎么验证的 |
|---|---|---|---|
| 1 | 金额一律整数微元 | `bigint` 列，列名以 `_micro` 结尾；搬迁时不乘不除 | 演练：逐行摘要一致；「余额 + 日志扣费 = 流水入账」在新旧两库同时成立 |
| 2 | 渠道凭证是 AES-256-GCM 密文 | `crypto.rs` 一行未改；密文列按字节搬运，不重新加密 | 演练：5 个存量密文用原密钥全部解密成功 |
| 3 | 计费扣费、兑换码核销各自在单个事务内 | 显式事务 + `tx_run!`；核销是一条条件更新 | 并发核销用例；冒烟：两次请求各扣 140 微元，分毫不差 |
| 4 | 用量行按 `request_id` 只落一次 | 哨兵表主键 + `ON CONFLICT DO NOTHING` | 并发落账用例 |
| 5 | API Key 只存 sha256，JWT 改密即失效 | `password.rs` 未改，相关列按字节搬运 | 迁移来的行与源库逐字节一致 |
| 6 | 降级闸门 | `schema_migrations`（4.4 节） | 单测：库比二进制新、迁移文件被改动，两种情况都拒绝启动 |
| 7 | 管理面 API 行为不变 | `openapi.yaml` 与生成物未动 | 120 个 e2e 用例只走 HTTP，全部通过 |

## 四、实现

### 4.1 驱动与连接

* `tokio-postgres` + `deadpool-postgres`。纯 Rust，不依赖 libpq，musl 静态编译实测无障碍；
  没有编译期连库的要求；SQL 都是显式的，只出现在 `postgres/` 各实现文件里。
* 每条连接建立时用启动参数固定好会话设置，之后不需要额外的 `SET` 往返：
  `search_path=<schema>`、`statement_timeout=60s`、`lock_timeout=10s`、
  `idle_in_transaction_session_timeout=30s`、`application_name=aikun`。表名因此不用带
  schema 前缀。
* 连接池：等连接最多 30 秒，建连超时 10 秒。回收方式是 `Verified`——连接归还前驱动会发
  一个空查询，把排在队列里的 `ROLLBACK` 冲刷掉（见 4.3 节的 `tx_run!`）。
* **不使用 TLS**（`NoTls`）：连接串里的 `sslmode` 不生效。只适合同机或可信网络；跨不可信
  网络时在前置代理上终结 TLS。
* 错误分两类：连接类（连不上、中途断开、`08*` 与 `57P01–03`）是 `StoreError::Unavailable`；
  服务端错误是 `StoreError::Failed`，文本带 SQLSTATE、约束名和表名。调用方靠**约束名**
  识别「重复」，所以唯一约束的名字是契约的一部分。

### 4.2 表结构

原则：记录 id 原样保留成不透明字符串，复合主键表用复合主键。只有 `user` 在 PostgreSQL 里
是保留字，改叫 `users`。初始结构在 `crates/aikun-store/src/postgres/migrations/0001_init.sql`。

| SurrealDB 表 | 记录 id | PostgreSQL 主键 | 关联与备注 |
|---|---|---|---|
| `store_meta` | — | `schema_migrations` | 版本闸门换了载体：每个 schema 一张表，记录已应用的迁移版本与校验和 |
| `user` | ulid | `users.id` | `username` 唯一 |
| `api_key` | uuid | `api_keys.id` | `key` 存 sha256，唯一；`user_id` 外键，删用户级联 |
| `provider` | ulid | `providers.id` | `models` / `protocols` / `model_mapping` 是 `jsonb`；`key_hash` 有索引 |
| `request_log` | ulid | `request_logs.id bigint` 自增 | **旧 id 不保留**。`user_id` / `api_key_id` / `provider_id` 不设外键 |
| `request_ledger_dedup` | request_id | `request_id` | 记账幂等哨兵 |
| `model_price` | ulid | `id` | `model` 唯一 |
| `api_key_usage_daily` | `[api_key, date]` | `(api_key_id, day)` | `day` 是 `date`；不设外键 |
| `usage_daily` | `[user, date]` | `(user_id, day)` | `day` 是 `date`；不设外键 |
| `channel_affinity` | `[api_key, model]` | `(api_key_id, model)` | 不设外键，渠道删除后的残留行选路时自然失效 |
| `proxy` | ulid | `proxies.id` | |
| `proxy_task` | `[provider, task_type]` | `(provider_id, task_type)` | `provider_id` 外键，删渠道级联；三个数组字段是 `jsonb` |
| `billing_transaction` | ulid | `id` | `user_id` 不设外键 |
| `redemption_code` | ulid | `id` | `code_hash` 唯一；`used_by` 不设外键 |
| `model_health` | `[provider, model]` | `(provider_id, model)` | `provider_id` 外键，删渠道级联 |
| `setting` | 键名 | `settings.key` | `value jsonb` |
| `zcode_oauth` / `zcode_account` | `[provider]` | `provider_id` | 外键，删渠道级联。`zcode_accounts.info` 旧库存 JSON 文本，新库是 `jsonb` |

类型对应：i32 计数 `integer`，i64 与金额 `bigint`，`float` → `double precision`，`bool` →
`boolean`，`datetime` → `timestamptz`（微秒精度；旧库的纳秒在搬迁时截断），JSON 一律 `jsonb`。

外键的取舍：**记账热路径的表不设外键**（`request_logs`、`usage_daily`、
`api_key_usage_daily`、`channel_affinity`、`billing_transactions`、`redemption_codes.used_by`），
行可以指向已删除的对象，读侧按「悬空即不存在」处理，与旧行为一致。**渠道侧表设外键 +
`ON DELETE CASCADE`**，删渠道时由数据库级联清理，旧实现里一段一段手写的级联删除不再需要。

### 4.3 事务与并发

* **手写事务一律走 `tx_run!` 宏。** `tokio-postgres` 在 `Transaction` 被丢弃时只是把
  `ROLLBACK` **排进**连接的写队列，并不会等它发出去；事务体里用 `?` 提前返回，连接就会
  带着「事务未结束」的状态和手里的锁回到池里，下一个使用者要等它超时。`tx_run!` 在出错时
  立即 `rollback().await`，成功时 `commit().await`；再加上连接池的 `Verified` 回收，双保险。
* 计费扣费：事务内先往哨兵表 `INSERT … ON CONFLICT (request_id) DO NOTHING`，影响 0 行
  说明已经落过账，直接回滚返回；然后写日志、累加当日计数器、扣余额。目前约 6 次往返。
* 兑换码核销：一条条件更新拿结果——
  `UPDATE redemption_codes SET status = 'used', … WHERE code_hash = $1 AND status = 'unused'
  AND (expires_at IS NULL OR expires_at > $now) RETURNING amount_micro`。0 行按原因分流
  （不存在 / 已用 / 已过期），有行才在同一事务里加余额、写流水。并发核销靠行锁。
* 计数器与汇总表：`INSERT … ON CONFLICT (主键) DO UPDATE SET … = … + $n`。
* 排序：`ORDER BY created_at DESC` 一律补上第二排序键 `id`，并发写入后同一时刻的行顺序
  才稳定。

### 4.4 结构迁移与降级闸门

迁移是带序号的 SQL 文件（`migrations/0001_init.sql` …，`include_str!` 进二进制）。改动已有
表要**追加**新文件，不要改旧文件：库内记录着每个迁移的 sha256 校验和，改了会拒绝启动。

启动时：schema 不存在就建 → 事务内拿咨询锁 `pg_advisory_xact_lock(4242, hashtext(schema))`
（多个实例同时启动也只会应用一次）→ 建 `schema_migrations` → 比对库内已应用的版本 →
逐个应用还没执行的迁移并记录 → 提交。两种情况拒绝启动：库里有二进制不认识的版本
（降级运行），或某个已应用的迁移校验和对不上（迁移文件被改动过）。

### 4.5 配置

| 参数 | 环境变量 | 默认 | 说明 |
|---|---|---|---|
| `--database-url` | `AIKUN_DATABASE_URL` | 必填 | `postgres://` 或 `postgresql://`，口令里的特殊字符做百分号编码 |
| `--db-schema` | `AIKUN_DB_SCHEMA` | `public` | 表所在的 schema，不存在时自动创建；小写字母、数字、下划线，不以数字或 `pg_` 开头 |
| `--db-pool-size` | `AIKUN_DB_POOL_SIZE` | `16` | 连接池上限 |
| （仅测试） | `AIKUN_TEST_DATABASE_URL` | 空 | 测试夹具与基准脚本用，指向专门的测试库 |

`AIKUN_SURREAL_URL` 与 `--surreal-url` 已删除。环境里还留着旧的 SurrealDB 变量，或
`AIKUN_DATABASE_URL` 填的是 `ws://` / `http://` 地址时，启动报错并给出改法；报错信息里
不带回显的口令。

### 4.6 测试夹具

每个用例在测试库里新建一个 schema（`t<pid><标签><序号>`，池大小 4），用完在 `Drop` 里
删除；另有一张登记表 `public.aikun_test_schemas`，进程异常退出留下的 schema 在 6 小时后
由后续的测试运行顺手清掉。`TestDb::new(标签)` 通过 `aikun-store` 的 `test-support` feature
开放给其它 crate 的测试目标，端到端测试启动子进程时把 schema 名和连接串一并传进去。

### 4.7 CI 与镜像

* CI 的数据库服务换成 `postgres:18`，就绪探测用 `pg_isready`。
* `docker-compose.yml` 不自带数据库，连接串由 `.env` 的 `AIKUN_DATABASE_URL` 给（与原先
  「外部 SurrealDB」的部署模型一致）。
* 镜像里同时带 `aikun-migrate`。

## 五、存量数据搬迁

### 5.1 工具

`aikun-migrate`（源码在 `crates/aikun-migrate`）从 SurrealDB 读、往 PostgreSQL 写：

```text
AIKUN_SURREAL_URL=ws://主机:8000?ns=aikun&db=aikun&user=...&pass=...   # 源
AIKUN_DATABASE_URL=postgres://用户:口令@主机:5432/库名                # 目标

aikun-migrate check                 # 试跑:读源库、算对账;目标库只建表,不写数据
aikun-migrate export --out <目录>   # 源库 → 快照(每表一个 jsonl + manifest.json)
aikun-migrate import --in <目录>    # 快照 → 目标库(整库替换)并对账
aikun-migrate copy [--out <目录>]   # 导出 + 导入一次完成
```

* **源库只读**：只发登录和 `SELECT`。访问方式是 HTTP 的 `/signin` 与 `/sql`；账号可能定义在
  root、命名空间、数据库任意一级，认证失败就换下一级再试。
* **目标库是整库替换**：清空目标 schema 的全部表再写入，在一个事务里完成，中途失败保持
  原样。目标 schema 里已经有数据时要显式加 `--replace`。
* 源库是**逐表读**的，不是同一时刻的快照。所以正式搬迁必须在旧网关停下之后做。

### 5.2 对账

每一行在三个位置之间流动的形态都是「按固定列序排列的类型化值」：SurrealDB 的 JSON 行 →
规范化 → 写入 PostgreSQL，同一份规范化结果再和 PostgreSQL 读回的行比较。每行序列化成规范
JSON 文本，整表排序后做 sha256 得到逐行摘要；源库快照与目标库读回**逐表、逐行、逐字段**
一致才算通过。另外算一遍给人看的关键合计：用户余额、日志扣费、流水按正负分开、兑换码
按状态、渠道密文 / 明文 key 的数量。

旧库的记录 id 是 SurrealQL 字面量文本（SurrealDB 4.x 的 JSON 输出），搬迁时解析出 key：
`` user:01J… ``、`` api_key:`550e…` ``（UUID 形状的 key 带反引号）、
`api_key_usage_daily:[api_key:`550e…`, '2026-12-02']`（数组元素可以是记录链接或字符串）。
`model_health` 的模型名只存在于 id 里，行上的 `model` 字段是空的，取 id 的第二段。

### 5.3 不搬的行

旧库没有外键，删掉父行之后子行会留在库里；新库删父行时是级联删除的。所以**父行已经不在
的子行不搬**，只计数并在报告里列出。带外键的五处：`api_keys.user_id`、
`proxy_tasks.provider_id`、`model_health.provider_id`、`zcode_oauth.provider_id`、
`zcode_accounts.provider_id`。其余悬空引用所在的表（日志、每日用量、亲和）不设外键，
原样保留。

哪一行转不动会报出它的记录 id 并中止，不静默跳过。

### 5.4 源库里的已知数据问题

`api_key_usage_daily` 里有一批 key **连反引号一起**存进去的行（如 key 为 `` `9cd3…` ``）。
来源是旧实现的 `rebuild_usage_counters`：它每次网关启动时按日志重建当天的计数器，从日志
的 JSON 链接取 key 时只剥了表名前缀，反引号留在了 key 里；而配额检查与用量累加查的都是
不带反引号的 key。后果是这些行永远读不到，并且网关每次重启后当天的每日额度都从零重新计。

搬迁时这些行原样保留（主键不冲突，新代码读不到它们）。新网关启动时会重建**当天**的
计数器、写进正确的 key，所以只有历史日期上的残留会留下来。想清掉的话，切换之后执行：

```sql
DELETE FROM api_key_usage_daily WHERE api_key_id LIKE '%`%';
```

### 5.5 演练结果（2026-12-10）

对着真实源库的只读拷贝，把数据搬进一个独立的演练 schema：

* 17 张表、约 1.18 万行，读源库 0.3 秒，写入 0.1 秒；逐行摘要 17 张表全部一致。
* 关键合计自洽：入账 11,000,000,000 微元，日志扣费 4,644,420,351，余额 6,355,579,649，
  两者相加正好等于入账。另用源库自己的聚合（`math::sum`）独立核对过口径。
* 3 行外键残留被跳过（`proxy_task` / `zcode_oauth` / `zcode_account` 各 1 行，都指向同一个
  已删除的渠道）。
* 新二进制（aarch64 musl）在演练副本上跑过一遍应用冒烟：启动、登录、各类列表、修改迁移
  来的渠道；5 个存量密文全部解密成功；经本地 mock 上游走通「建价格 / 渠道 / Key → 对话 →
  扣费 → 日志、当日计数器、亲和、去重表」的完整链路，日志里没有错误。

## 六、切换步骤

1. **准备。** PostgreSQL 实例就绪，新二进制与迁移工具已就绪，快照目录建好且只给属主读写
   （里面有渠道密文与口令哈希）。
2. **预检。** 旧网关还在跑的时候先执行 `aikun-migrate check`：只读源库，确认每一行都转得
   动，并打印行数与关键合计。
3. **停旧网关**，等在途请求结束。从这一步起到第 6 步结束，服务不可用。
4. **搬迁。** `aikun-migrate copy --out <快照目录>`（目标 schema 非空时加 `--replace`），
   确认输出里有「对账通过」。
5. **换配置。** `AIKUN_DATABASE_URL` 改成 PostgreSQL 地址，删除 `AIKUN_SURREAL_URL`。
   **`AIKUN_JWT_SECRET` 与 `AIKUN_ENCRYPTION_KEY` 保持原值**，否则存量密文解不开、登录态
   全部失效。
6. **启动新版本并冒烟**：`/api/health` 正常；用原来的账号密码能登录；用原来的 API Key
   能对话；渠道列表完整。
7. 冒烟不过就按第七节回滚。通过之后删除快照目录。SurrealDB 那边暂时不动：Aikun 不再
   连它，旧命名空间原样留作回滚副本；同一个实例上还有别的应用在用时，容器要继续跑。
   确认不需要回滚（建议观察两周）之后，再清理 Aikun 的命名空间和 `aikun-migrate`。

### 本次切换的实际执行（2026-12-10）

准备阶段先在 2999 端口起了一个 PostgreSQL 版实例与旧网关并行跑了几天，同一份数据、同一个
库，用来确认功能没问题；期间把渠道的 token 换取地址指向不可达的本地端口、关掉 ZCode 自动
领取，避免两个实例轮换同一个 refresh token 把对方踢下线。正式切换用一个独立脚本在服务器上
一次跑完（旧网关一停，发起切换的会话就会断，所以不能分几步远程操作）：

1. 预检（`--dry-run`）：旧网关健康、两个二进制校验和与验证过的一致、`aikun-migrate check`
   只读试跑通过。
2. 停 2999 预览实例，停旧网关。
3. 最终搬运 + 读回对账：12604 行、17 张表逐行一致；用户余额、日志扣费、流水入账、渠道密文
   数、兑换码面值等 6 项关键合计源库与目标库完全相等。3 行指向已删除父行的孤儿数据（旧库
   没有外键，删父行时留下的）没有搬，目标库是级联删除的，搬运工具会计数并说明。
4. `.env` 改写（原文件备份为 `.env.before-pg`，权限 600），二进制换新（旧的是
   `aikun.surrealdb-0.8.0`），在原来的 tmux 窗口里重新 `./aikun`。
5. 验证：`/api/health` 200、`/proc` 里新进程在监听 3000、日志里有「PostgreSQL 已连接」、
   `pg_stat_activity` 里有网关的连接；随后用真实凭证发一条对话，返回正常且 `request_logs`
   记下了这一笔。任何一步不过都自动回滚。

`api_key_usage_daily` 里有 3 行历史数据的主键带反引号（旧版本计数器的 bug 留下的，配额检查
读不到它们），按原样搬了过来，不影响使用；想清掉见第五节末尾的 `DELETE`。

## 七、回滚

* 切换当时旧二进制与旧 `.env` 是留着的，一键回滚脚本 `/home/user/Aikun/cutover-pg.sh
  --rollback` 一直在。**2026-12-10 切换验收通过后，用户确认迁移完成，这些东西已删除，
  回滚路径不再存在**：`aikun.surrealdb-0.8.0`、`.env.before-pg` 已删，SurrealDB 里的
  `aikun` 命名空间也已 `REMOVE NAMESPACE`。
* 删之前导出了整库备份：`/home/user/surrealdb/aikun-backup-20261210-060503/`（700，含
  `aikun-aikun.surql` 3.9 MB 与 `aikun-aikun-test.surql`）。要考古或者临时查旧数据，从这份
  备份起；SurrealDB 实例本身还在跑（`soul` / `sight` / `scout` / `main` 还在用），只是没有
  Aikun 的数据了。
* 搬迁对目标库是整库替换，重跑一遍即可，不依赖上一次的结果。

## 八、与原计划的差异

| 原计划 | 实际 | 原因 |
|---|---|---|
| 数据放命名卷 `aikun-pgdata` | 数据放本地目录（bind mount），不用卷 | 改为便于直接查看和备份；卷一并清理 |
| `request_logs.id` 保留旧 id（`text`） | `bigint` 自增 | 高频追加的表用短整数主键更省；旧 id 对外没有含义，列表按时间排序 |
| `model_prices` 以模型名为主键 | `id` + `model` 唯一约束 | 旧库的记录 id 本来就是 ULID，沿用 |
| `models` / `protocols` 用 `text[]` | `jsonb` | 行模型里这两个字段是 JSON 文本，`jsonb` 不必来回转换 |
| `usage_daily.date` 仍是字符串 | `date` | 按日过滤与聚合用原生日期 |
| 搬迁按记录 id `UPSERT`、幂等可重跑 | 整库替换 + 读回逐行对账 | 源库停写之后没有增量需求；逐行对账比「可重跑」更直接地证明结果正确 |
| 三项抽查（余额合计、扣费合计、密文逐字节） | 逐行逐字段摘要 + 关键合计 | 同上，抽查包含在逐行对账里 |
| 阶段 0 先修 `local-ubuntu` 的时钟 | 不再依赖数据库时钟；主机时钟已同步 | 4.5 节的「一套时钟」让过期判断与数据库主机无关 |
| 文档是「迁移手册」 | 本文 | 设计记录 + 切换手册合一 |

## 九、遗留事项

1. **记账事务约 6 次往返。** 吞吐从并发 10 起就不再上升（约 900 QPS，见 README「性能与
   容量」），上限在每请求的数据库往返上。可以把这几条语句合并成一条 CTE。
2. **驱动没有启用 TLS。** 跨不可信网络部署之前要补上，或在中间加 TLS 代理。
3. **`api_key_usage_daily` 里带反引号 key 的历史残留行**，见 5.4 节。
4. **`.cargo/config.toml` 的 `-Wl,-no_compact_unwind`** 当初是因为 `surrealdb` 把二进制撑大
   才加的。依赖移除后可以试着去掉；它会让 macOS 上的测试在断言失败时直接 `SIGABRT`，看不到
   断言信息。
5. **SurrealDB 里 Aikun 的命名空间**在确认不需要回滚之后清理；同一实例上还有别的应用
   时不要停容器。`aikun-migrate` 也只保留到那时。

# Aikun

**轻量、稳定的 AI 网关**——多渠道聚合、故障转移、双协议接入。单二进制,数据库用 PostgreSQL。

[![License: AGPL v3](https://img.shields.io/badge/License-AGPL%20v3-blue.svg)](https://www.gnu.org/licenses/agpl-3.0)
[![Release](https://img.shields.io/github/v/release/Zumpyx/aikun)](https://github.com/Zumpyx/aikun/releases)
[![Build](https://img.shields.io/github/actions/workflow/status/Zumpyx/aikun/release.yml)](https://github.com/Zumpyx/aikun/actions/workflows/release.yml)

```
客户端(OpenAI / Anthropic SDK)──▶ Aikun ──固定渠道 / 失败再切换──▶ 渠道 A(OpenAI 协议)
                                      │                       ──▶ 渠道 B(Anthropic 协议)
                                      └── 协议自动双向转换 ──────▶ 渠道 C(Socks5 代理)
```

## 特性

- **多协议接入**:同时暴露 OpenAI(`/v1/chat/completions`)、OpenAI Responses(`/v1/responses`,可用于 codex)与 Anthropic(`/v1/messages`)兼容端点。请求在网关内部自动转换为渠道的原生协议,双向转换覆盖流式、工具调用与图片;embeddings / moderations / images / rerank 端点按模型选路字节级透传(仅 openai 协议渠道,无协议转换)
- **多渠道聚合**:同一模型可挂多个渠道。第一次按延迟、优先级、权重、健康度加权选路,之后同一把 API Key 请求同一个模型会固定走这个渠道(上游提示缓存按渠道分开,中途换渠道等于缓存作废);这个渠道失败、不健康或解不开密钥时才切换,切换成功后改钉到新渠道。连续失败或凭证失效(401/403)自动禁用渠道;上游限流或额度不足时渠道**临时冷却**(默认限流 5 分钟、额度不足 10 分钟,上游 `Retry-After` 优先,每渠道可覆盖),到期自动恢复,期间的请求直接走其它渠道;同一渠道连续冷却失败超过 5 次后等待时间逐次翻倍、最长 24 小时,成功请求或手动启用/解除冷却/重置状态会重新计时;连续失败自动禁用的渠道在健康探测通过后自动重新启用;支持按 API Key 批量添加(每行一个 key 各建一个渠道,保留 key↔账号 1:1 对应,重复 key 按哈希自动拒绝)
- **渠道级代理**:每个渠道可单独配置 Socks5 / HTTP 代理,并可一键创建渠道副本,方便管理同渠道的多个账号
- **模型映射**:每个渠道可配「请求的模型名 → 发往上游的模型名」:给长名字起别名(请求 `deepseek-flash`、发往上游 `deepseek-v4.1-flash`)、让多个渠道以同一个名字对外提供服务,或把某个模型重定向到同渠道的另一个模型。别名参与选路并出现在 `/v1/models`,响应里回显请求名,计价与密钥白名单按别名算;渠道表单与详情里逐行编辑,详情里可按别名实测
- **计费与兑换码**:按模型价格表实时计费(整数微元记账,无浮点漂移);余额不足即 402 拒绝请求;管理员可批量生成兑换码,用户在钱包页自助充值,并查看当前在售模型的只读价格
- **Key 限额**:每把 API Key 可独立配置每分钟请求数、每日 Token 额度与并发请求上限
- **健康观测**:渠道健康检查(默认每 30 秒 ping 一次)+ 模型级测试矩阵(每 30 分钟自动探测,绿/红/灰小方格一目了然),也可手动单点测试或一键全测
- **渠道适配器**:每种上游是一个渠道适配器(`ChannelAdapter`),URL、鉴权、请求/响应修补都在适配器里;兼容 OpenAI/Anthropic 的上游直接用「通用」类型,特殊上游(如 Grok Build、Kimi Code、MiniMax Code、WorkBuddy、Qoder)新增一个适配器即可接入,详见 [docs/refactor-plan.md](docs/refactor-plan.md)
- **响应缓存**:非流式请求的网关侧响应缓存,默认关闭;进程内内存后端(零外部依赖),按用户隔离、命中照常计费;管理端「数据总览」卡可运行时切换 `off` / `deterministic` / `always` 与 TTL,实时查看命中 / 未命中 / 写入 / 缓存条目与命中率(`GET/PATCH /api/cache`)
- **容量感知调度**:每次上游响应记录 `rate-limit` 剩余量(remaining=0 冷却到 reset 时间);订阅渠道从账号额度快照(ZCode 限额窗口 / MiniMax 百分比 / WorkBuddy·Qoder credits / Kimi·Grok 额度)取剩余量并由后台定时刷新;通用渠道可设每日 / 每月 Token 预算。后台按 `request_logs` 聚合消耗速率与已用量,剩余偏低或预计很快耗尽时自动降权换渠道,明确耗尽则冷却到重置时间(`GET /api/channels/capacity`,渠道详情可看今日 / 本月消耗、速率、预计耗尽与余量)
- **限流 / 排队不重试**:429、额度不足(402 / 额度类 403)与平台排队不再等待或重试同一渠道;Qoder 排队与 ZCode 闲时免费通道排队立即置冷却并切换渠道,ZCode「限额将在 … 重置」等错误体里的重置时间直接作为冷却截止;全部渠道都耗尽时回 429 + `Retry-After`
- **渠道信息自动更新(限速)**:订阅渠道(ZCode / MiniMax / WorkBuddy / Qoder / Kimi / Grok)的账号信息与额度快照由后台自动刷新,默认每渠道 300s 一次、按渠道 id 确定性错峰(≤ 间隔的 1/4)、任意两次上游刷新至少间隔 1500ms、失败指数退避(最长 1 小时)、全局单并发;详情页打开自动读取缓存并每 20~30s 轮询(只读缓存,零上游调用),不用每次点「重新获取」;没有缓存/过期的渠道由后台调度自动拉取。后台自动刷新**不会覆盖渠道模型清单**:上游目录里未加入渠道的模型在详情页以提醒展示,点「查看并同步」由你勾选确认;手动「获取模型 / 重新获取」仍按原行为同步模型目录。
- **轻量稳定**:Rust 编写,单二进制内嵌管理前端;数据放在 PostgreSQL。musl 静态编译,解压即跑
- **安全默认**:API Key 哈希存储(明文仅在创建时展示一次)、JWT 改密即失效、登录限流、CSP / CORS 白名单、渠道凭证脱敏回显

## 预设渠道

添加渠道时点一下名称即可，不用填地址，贴上 API Key 就行。模型列表会用这把 Key 向该平台实时拉取。

<table>
  <tr>
    <td width="360" align="center" valign="top">
      <a href="https://www.orcarouter.ai"><b>OrcaRouter</b></a>
      <br />
      <sub>OpenAI 兼容聚合网关，按上游标价接入多家模型。</sub>
      <br /><br />
      <code>https://api.orcarouter.ai</code>
      <br />
      <a href="https://docs.orcarouter.ai">文档</a> · <a href="https://www.orcarouter.ai/zh-CN/built-with">案例</a>
    </td>
  </tr>
</table>

选「自定义」时仍可手填任意 Base URL。

## 快速开始

### 1. 下载预编译二进制

从 [Releases](https://github.com/Zumpyx/aikun/releases) 下载对应平台的压缩包:

| 平台 | 产物 |
|---|---|
| Linux x86_64 / ARM64(静态 musl) | `aikun-*-linux-musl.tar.gz` |
| Windows x86_64 / ARM64 | `aikun-*-windows-gnullvm.zip` |
| macOS x86_64 / Apple Silicon | `aikun-*-apple-darwin.tar.gz` |

### 2. 运行

需要一个 PostgreSQL(开发与测试基于 18)。把连接串写进环境变量或工作目录的 `.env`,然后启动;表结构会自动创建 / 升级:

```bash
export AIKUN_DATABASE_URL='postgres://用户:口令@127.0.0.1:5432/aikun'
./aikun                          # 默认监听 127.0.0.1:3000
./aikun --host 0.0.0.0:3000      # 需要对外提供服务时
```

浏览器打开 `http://localhost:3000` 即为管理端。首次启动会创建管理员账号 `admin`,**随机密码只在启动日志中打印一次**,请立即登录并修改。注意:Docker 部署下 `docker logs aikun` 在容器存活期内可随时回捞该密码,改密后按需清理/滚动容器日志。

### 3. Docker 部署(可选)

镜像发布在 GHCR(`ghcr.io/zumpyx/aikun`),多架构(linux/amd64、linux/arm64),约 20MB。`docker-compose.yml` 就是生产部署配置(需要 Docker Compose 2.24+):**网关用发布的轻量镜像,数据库用官方 `postgres:latest` 镜像**,不需要预先准备配置文件——JWT 密钥与库口令在首次启动时自动生成。

```bash
# 方式一:docker compose(推荐)
docker compose pull && docker compose up -d
docker logs aikun   # 首次启动查看随机 admin 密码

# 方式二:纯 docker(数据库自备)
docker run -d --name aikun --restart unless-stopped \
  -p 3001:3000 \
  -e AIKUN_JWT_SECRET=$(openssl rand -hex 32) \
  -e 'AIKUN_DATABASE_URL=postgres://user:password@host:5432/aikun' \
  ghcr.io/zumpyx/aikun:latest
```

compose 里的三个服务:

- `init`:一次性任务。首次启动生成随机的 JWT 密钥与库口令,写进 `./secrets/aikun/.env`(网关的密钥与连接串)和 `./secrets/postgres/password`(PostgreSQL 读取的口令文件),权限 600、属主分别是两个镜像里的运行用户;之后每次启动发现文件已在就跳过。密钥不写在 compose 里,也不进容器的环境变量。
- `postgres`:官方 `postgres:latest`,按官方 compose 示例的写法,不带自定义启动参数;口令经官方镜像的 `POSTGRES_PASSWORD_FILE` 从文件读取;数据 bind 挂到 `./pgdata`(备份用 `pg_dump`),目录不存在会自动创建,属主由镜像入口脚本处理;健康检查通过后网关才启动;默认不对宿主机开 5432,需要外部客户端时在 compose 里放开并只绑 `127.0.0.1`。`latest` 换到新的主版本后,容器会因为旧主版本的数据目录还在而拒绝启动(日志里有说明,不会静默新建空库):把镜像钉回原主版本即可恢复,要升级数据库再用 `pg_upgrade`。
- `aikun`:GHCR 上的发布镜像,不在服务器上编译;`./secrets/aikun/.env` 挂在工作目录,密钥与连接串由程序启动时读取。宿主机端口改 `AIKUN_PORT`,镜像版本用 `AIKUN_TAG` 钉住(默认 `latest`)。

数据与密钥都在当前目录:库在 `./pgdata`,口令与密钥在 `./secrets`。备份时两者一起备——库有数据而口令文件丢失时 `init` 会拒绝启动并提示;想彻底重置就删掉这两个目录再 `docker compose up -d`(`docker compose down` 不会动它们)。

可选配置(超时、缓存、自动任务等)写进同目录的 `.env` 即对容器生效(模板见 `env.example`;没有这个文件也行)。**从旧版 compose 升级**:`.env` 里的 `AIKUN_JWT_SECRET` 与 `POSTGRES_PASSWORD` 可以保留(自动生成的值会沿用 / 让位于它们),但要删掉 `AIKUN_DATABASE_URL` 这一行——它会被原样注入容器,盖掉自动生成的连接串;数据库已经在 PostgreSQL 18 上初始化过的,把镜像改成 `postgres:18`。

三个容器都带 `no-new-privileges`,两个常驻容器的日志由 Docker 滚动(单文件 10MB、保留 3 份)。

容器内配置通过 `AIKUN_*` 环境变量注入(见下方配置表)。数据库不在镜像里,纯 `docker run` 时连接串指向你自己的实例。容器默认监听 `0.0.0.0:3000`。compose 里没有 `build`(服务器上不编译);要自己构建镜像用 `docker build -t ghcr.io/zumpyx/aikun:latest .`,产物同样内置 `aikun-migrate`(从 SurrealDB 升级时搬迁存量数据用)。


配置加载口径:**裸机启动自动加载工作目录的 `.env`;Docker 部署经 compose 的 `env_file: .env` 注入容器**(这个文件可省略;也可直接写在 compose 的 `environment` 里,同名项 `environment` 优先)。自动生成的密钥与连接串来自挂进工作目录的 `secrets/aikun/.env`,优先级最低。

### 4. 从源码构建(可选)

```bash
cargo build --release                                        # 本机构建
cargo zigbuild --release --target x86_64-unknown-linux-musl  # 静态交叉编译
```

## ⚠️ 重要:设置 JWT_SECRET

未设置 `AIKUN_JWT_SECRET`(或仍是内置的公开默认值)时服务拒绝启动——默认值是公开的,任何人都能伪造管理员身份接管平台。裸机运行前务必设置强随机密钥;Docker compose 部署会自动生成:

```bash
export AIKUN_JWT_SECRET=$(openssl rand -hex 32)
```

密钥至少 32 字符,过短将拒绝启动。`--jwt-secret` 命令行传参会暴露在进程列表(`ps`)中,生产环境请用环境变量。

该密钥缺省时同时用于派生渠道上游 key 的静态加密密钥(AES-256-GCM,密文以
`enc:v1:` 前缀落库):回退模式下**部署后请勿更换**,否则已加密的渠道 key
无法解密,所有已签发 JWT 也会同时失效。设置独立的 `AIKUN_ENCRYPTION_KEY`
(见配置表)后加密密钥即与之解耦,可自由轮换 JWT secret。

忘记 admin 密码时,设置 `AIKUN_RESET_ADMIN_PASSWORD=<新密码>` 重启即可重置
(旧会话全部失效,密码不会打印到日志);用完后请立即移除该变量再重启。

## 配置

配置优先级:**`AIKUN_*` 环境变量 > 命令行参数 > 默认值**。参数支持 `--key value` 与 `--key=value` 两种写法,完整列表见 `./aikun --help`。

| 参数 | 环境变量 | 默认值 | 说明 |
|---|---|---|---|
| `--host` | `AIKUN_HOST` | `127.0.0.1:3000` | 监听地址 |
| `--jwt-secret` | `AIKUN_JWT_SECRET` | (内置公开默认值,不设则拒绝启动) | JWT 签名密钥 |
| `--encryption-key` | `AIKUN_ENCRYPTION_KEY` | (空,派生自 JWT secret) | 渠道 key 静态加密密钥 |
| `--jwt-expires-in` | `AIKUN_JWT_EXPIRES_IN` | `604800` | JWT 有效期(秒) |
| `--database-url` | `AIKUN_DATABASE_URL` | (必填,不设则拒绝启动) | PostgreSQL 连接串,`postgres://` 或 `postgresql://`,如 `postgres://用户:口令@主机:5432/库名`;口令含特殊字符时做百分号编码。只接受 PostgreSQL 地址:旧版的 `ws://`(SurrealDB)地址和 `AIKUN_SURREAL_URL` 会被拒绝并提示改法 |
| `--db-schema` | `AIKUN_DB_SCHEMA` | `public` | 存放数据表的 schema,不存在时自动创建;同一实例里跑多套网关时各用各的 |
| `--db-pool-size` | `AIKUN_DB_POOL_SIZE` | `16` | 连接池上限。要给同一实例上的其它客户端留出连接数 |
| (仅环境变量) | `AIKUN_TEST_DATABASE_URL` | (空) | 测试与基准脚本用的连接串,指向一个**专门的测试库**(每个用例在其中新建临时 schema),不要指向正在使用的业务库 |
| `--health-check-interval` | `AIKUN_HEALTH_CHECK_INTERVAL` | `30` | 健康检查间隔(秒) |
| (仅环境变量) | `AIKUN_MODEL_TEST_INTERVAL_SECS` | `1800` | 后台模型实测间隔(秒):每轮探测所有启用渠道的每个模型;所有渠道都连不上(出网中断)时整轮跳过,不刷红叉也不动渠道健康度;每轮顺带清掉已到期的渠道冷却 |
| (仅环境变量) | `AIKUN_LOG_FILE` | (空) | 运行日志在 stdout 之外同时写入这个文件(不带 ANSI 颜色码,按大小轮转)。以 `~` 开头时展开成 home 目录,上级目录自动创建;不设则只写 stdout。前台 / tmux 里手起时建议设上,终端回滚区留不住几行日志 |
| (仅环境变量) | `AIKUN_LOG_MAX_MB` / `AIKUN_LOG_KEEP` | `64` / `5` | 单个日志文件的上限(MiB)与轮转后保留的旧文件份数:`aikun.log.1` 最新、`.5` 最旧 |
| `--max-retries` | `AIKUN_MAX_RETRIES` | `3` | 单请求最大渠道尝试次数 |
| `--auto-disable-threshold` | `AIKUN_AUTO_DISABLE_THRESHOLD` | `5` | 连续失败自动禁用阈值 |
| `--rate-limit-cooldown-secs` | `AIKUN_RATE_LIMIT_COOLDOWN_SECS` | `300` | 渠道被上游限流(429)后的默认冷却时长(秒):冷却期内不参与选路、不计连败、不禁用,到期自动恢复。上游给了 `Retry-After` 以它为准;渠道上可单独覆盖 |
| `--quota-cooldown-secs` | `AIKUN_QUOTA_COOLDOWN_SECS` | `600` | 渠道额度不足(402、错误体写明余额/额度不足的 403/429)后的默认冷却时长(秒),规则同上;连续失败超过 5 次后等待逐次翻倍(上限 24 小时) |
| (仅环境变量) | `AIKUN_CAPACITY_USAGE_REFRESH_SECS` | `30` | 容量后台聚合 `request_logs` 用量、同步额度快照与耗尽冷却的周期(秒) |
| (仅环境变量) | `AIKUN_ACCOUNT_INFO_REFRESH_SECS` | `300` | 订阅渠道账号信息/额度快照自动刷新的每渠道基础间隔(秒);新变量优先,未设置时兼容旧 `AIKUN_QUOTA_REFRESH_SECS` |
| (仅环境变量) | `AIKUN_ACCOUNT_INFO_MIN_GAP_MS` | `1500` | 任意两次上游账号信息刷新之间的全局最小间隔(毫秒),控制刷新速度 |
| (仅环境变量) | `AIKUN_ZCODE_OFFPEAK_WAIT_SECS` | `0` | ZCode 闲时免费通道排队等待预算(秒);0 = 不等,回退订阅路径/切换渠道 |
| `--request-timeout-secs` | `AIKUN_REQUEST_TIMEOUT_SECS` | `120` | 单次上游请求超时(秒) |
| `--log-retention-days` | `AIKUN_LOG_RETENTION_DAYS` | `30` | 请求日志保留天数 |
| `--cors-allowed-origins` | `AIKUN_CORS_ALLOWED_ORIGINS` | (空,仅同源) | CORS 白名单,逗号分隔 |
| `--trust-x-forwarded-for` | `AIKUN_TRUST_X_FORWARDED_FOR` | (关) | 置 `1` 信任 X-Forwarded-For,仅限可信反代之后 |
| `--cache-mode` | `AIKUN_CACHE_MODE` | `off` | 响应缓存:`off` / `deterministic`(仅 temperature=0)/ `always`。管理端 `PATCH /api/cache` 保存的设置重启后仍会覆盖这里的默认值 |
| `--cache-ttl-secs` | `AIKUN_CACHE_TTL_SECS` | `300` | 缓存有效期(秒) |
| `--cache-max-entries` | `AIKUN_CACHE_MAX_ENTRIES` | `10000` | 内存缓存最大条目数 |
| `--cache-max-entry-bytes` | `AIKUN_CACHE_MAX_ENTRY_BYTES` | `1048576` | 单条缓存响应大小上限 |
| `--cache-scope` | `AIKUN_CACHE_SCOPE` | `user` | `user`(按用户隔离)/ `global`(仅单租户建议) |
| `--cache-hit-billing` | `AIKUN_CACHE_HIT_BILLING` | `full` | 命中缓存是否计费:`full` / `free` |
| (仅环境变量) | `AIKUN_RESET_ADMIN_PASSWORD` | (空) | 置为新密码重启即重置 admin,用完立即移除(见上文) |

也可将 `AIKUN_*` 变量写入工作目录的 `.env` 文件(参考 [env.example](env.example)),启动时自动加载,效果等同于 shell 环境变量(shell 中已存在的同名变量优先,不会被 `.env` 覆盖)。`.env` 已被 `.gitignore` 排除,不会被提交。

日志级别由 `RUST_LOG`(tracing EnvFilter,无 `AIKUN_` 前缀)控制,默认 `aikun=info,tower_http=info`;排查时可设 `RUST_LOG=aikun=debug`。

## 使用

接入方式与官方 API 完全兼容,将 base_url 指向网关即可。

**OpenAI 协议**

```bash
curl http://localhost:3000/v1/chat/completions \
  -H "Authorization: Bearer sk-你的APIKey" \
  -H "Content-Type: application/json" \
  -d '{"model": "gpt-4", "messages": [{"role": "user", "content": "hi"}]}'
```

**Anthropic 协议**

```bash
curl http://localhost:3000/v1/messages \
  -H "x-api-key: sk-你的APIKey" \
  -H "anthropic-version: 2023-06-01" \
  -H "Content-Type: application/json" \
  -d '{"model": "claude-3-5-sonnet", "max_tokens": 1024, "messages": [{"role": "user", "content": "hi"}]}'
```

无论上游渠道是哪种协议,网关都会自动双向转换——客户端协议与渠道协议可自由组合。

**OpenAI Responses 协议**(codex 等客户端使用)

```bash
curl http://localhost:3000/v1/responses \
  -H "Authorization: Bearer sk-你的APIKey" \
  -H "Content-Type: application/json" \
  -d '{"model": "gpt-5", "input": "hi", "stream": true}'
```

**路径里的 `/v1` 可带可不带**:每个代理端点都同时接受 `https://网关/v1/chat/completions`、`https://网关/chat/completions`,客户端把 base_url 填成带 `/v1` 的地址、SDK 又拼了一层 `/v1` 也没问题(`/v1/v1/chat/completions`)。只对代理端点生效,管理端页面与 `/api/**` 不受影响。

**模型名一律小写对外**:`/v1/models`、价目表等对外只暴露小写模型名(各渠道写法不同也只列一个);库内保留各渠道自己的写法用于转发,请求仍大小写不敏感。

渠道勾选 `Responses` 支持协议时按原生透传(复用该渠道的 OpenAI Base URL,保留 reasoning 等 responses 专有特性);未勾选时自动降级为协议转换——openai 渠道转成 `/chat/completions`,anthropic 渠道经组合转换承接。

**协议转换边界**:跨协议转换时部分对方协议特有的字段会被静默丢弃——OpenAI→Anthropic 丢 `response_format`/`logit_bias`/`n`/`seed`/两个 penalty,`max_tokens` 缺省 4096(长输出需显式设置);Anthropic→OpenAI 丢 `top_k`/`metadata`。`reasoning_content` 与 Anthropic 的 `thinking` 块会互相转发(可选的 `reasoning_signature` 一并带上),内容块上的 `cache_control` 会保留;请求体里已经有的 `thinking` 对象原样带到对端,不会根据 `reasoning_effort` 生成 `budget_tokens`。这些是中转站和部分官方兼容接口使用的扩展,官方 `api.openai.com` 遇到不认识的字段可能返回 400。Responses→chat/completions 仍丢 `store`/`include`/`reasoning`/`previous_response_id` 与 `web_search` 等内置工具。客户端与渠道同协议时不转换。

API Key 的 `expires_at` 建议传带时区的 RFC3339;无时区的输入(如 `2026-08-01 12:00`)按 **UTC** 解释。

管理端功能:渠道管理(预设渠道点选名称、只填 Key，模型列表向官方实时拉取；也可自定义 Base URL；一键获取模型列表后勾选要开放的模型、逐个增删模型(详情页也能直接加/删),给同一上游的不同账号只开部分模型;创建副本、按 key 批量添加;渠道冷却状态与每渠道冷却时长、自动禁用后的自动恢复、状态筛选与批量清冷却 / 重置状态;账号信息后台自动刷新、详情页自动加载并轮询、上游新模型只提醒不自动改清单);渠道列表有「用量 / 余量」概览列与自动刷新;模型页按模型级实测显示健康矩阵(不再被渠道级 healthy 掩盖);账号信息、容量、冷却、模型实测结果在打开/重开的详情里自动显示,无需每次手动获取、模型健康矩阵、请求测试(流式/非流式)、API Key 管理(每分钟限流 / 每日额度 / 并发上限)、日志审计(关键词搜索、渠道筛选、翻页,点一行看单条详情与完整错误信息)、用户管理(仅管理员创建,支持批量)、计费(价格表、余额调账)、兑换码批量生成。

## 架构与扩展

多 crate workspace(0.5 结构迁移已完成;结构定稿见 [docs/architecture-v0.5.md](docs/architecture-v0.5.md),阶段与纪律见 [docs/roadmap-v0.5.md](docs/roadmap-v0.5.md)):

```
aikun/src/            二进制 crate:装配与运行时(main.rs)
├── api/proxy/        薄 HTTP 层:/v1/* 代理端点(chat / messages / responses / passthrough)
├── pipeline/         请求管线:准入(白名单/余额/限额)→ 缓存 → 选路 → 转换 → 发送 → 故障转移 → 流式 → 记账
│                     mod.rs 编排 · dispatch.rs 重试/故障转移 · stream.rs 流式转发 · admission.rs 准入
├── channel/          渠道运行时:transport(client 复用 / 代理 / 超时)、selector(亲和 + 加权评分)、
│                     registry(拓扑快照缓存)、health、model_test
├── cache/            响应缓存:CacheBackend trait + 进程内 memory 后端(默认关闭)
├── billing/          价格表与记账(日志 + 扣费同事务)
└── auth/ crypto.rs db/ models/ frontend/

crates/
├── aikun-protocol/   协议层(纯数据变换,无网络无 DB):enum Protocol + 穷举 match;sse / usage /
│                     stream / error,openai/ anthropic/ responses/ 各含 request / response / stream 转换
├── aikun-channels/   渠道适配器:adapters/(ChannelAdapter 编译期静态注册,generic / deepseek /
│                     zai-plan / bigmodel-plan / zcode / grok-build / kimi-code / minimax-code /
│                     workbuddy / qoder)、provider、url
├── aikun-openapi/    管理面 API 脚手架(openapi.yaml 经 scripts/gen-api.sh 生成,勿手改)
├── aikun-admin/      管理面 API 业务实现(impl 生成的 AuthApi / UserApi / AdminApi trait)
└── aikun-store/      仓储层:PostgreSQL 连接池 / 版本化迁移 / 行映射 / 静态加密 / 口令哈希 / 默认价格播种
```

**新增一种渠道**:上游兼容 OpenAI / Anthropic 时无需写代码,选「通用」即可。特殊上游在 `crates/aikun-channels/src/adapters/` 新建 `xxx.rs` 实现 `ChannelAdapter`(只覆写与标准协议不同的钩子:`chat_url` / `auth_headers` / `prepare_request` / `normalize_response` / `normalize_stream_event`),在 `adapters/mod.rs` 声明模块并在 `ChannelRegistry::builtin()` 注册一行,管理端「渠道类型(适配器)」下拉即可选择。适配器在编译期注册,不是运行时插件系统。完整设计与各阶段进度见 [docs/refactor-plan.md](docs/refactor-plan.md)。

**订阅型账号渠道**(在线登录、refresh token 托管、账号活动,如 ZCode / Grok Build / Kimi Code / MiniMax Code / WorkBuddy / Qoder)在适配器之外,还要在 `aikun/src/channel/` 下各有一个模块:`init(…)` 在启动时注入上游根并把本应用登记进凭证管理器,外加登录 / 账号信息 / 活动接口与每日定时任务。上游根必须留成配置项(`AIKUN_<渠道>_*`)——端到端测试靠它把全部上游流量指向模拟服务,写死的话测试会带着假凭证去敲真实上游。

**响应缓存**:设置 `AIKUN_CACHE_MODE=deterministic` 开启,或在管理端「数据总览 → 响应缓存」卡里切换模式与 TTL(保存到 settings,重启后仍生效;界面实时显示命中 / 未命中 / 写入 / 条目数与命中率)。只缓存非流式成功响应;准入检查先于缓存(余额/限额不会被绕过);未命中且可缓存时响应头带 `x-aikun-cache: MISS`,命中时带 `x-aikun-cache: HIT` 且不再请求上游,请求日志照常记录(`provider_id` 为空);请求头 `Cache-Control: no-cache` / `no-store`、带 tools 或多模态图片的请求会跳过。`GET/PATCH /api/cache` 是对应的管理接口。

**容量与调度**:容量状态是进程内、可重建的调度缓存,事实(用量、冷却、账号额度快照)仍在库里。三个剩余量来源:上游响应的 `x-ratelimit-*` / `anthropic-ratelimit-*` 头;订阅渠道已落库的账号额度快照(ZCode 5h/周窗口、MiniMax 额度百分比、WorkBuddy / Qoder credits、Kimi / Grok 额度),后台按 `AIKUN_ACCOUNT_INFO_REFRESH_SECS`(默认 300s)错峰限速刷新;渠道表单里的「每日 / 每月 Token 预算」(0 = 不限制),用量按 `request_logs` 的 `provider_id` 每 `AIKUN_CAPACITY_USAGE_REFRESH_SECS` 秒聚合。剩余比例低于阈值、或按近 10 分钟 / 1 小时速率预计很快耗尽时该渠道降权(其它渠道优先),明确耗尽(rate-limit remaining=0、额度 0、预算用尽)则冷却到 reset / 日界 / 月界。`GET /api/channels/capacity` 返回每个渠道的剩余量、今日 / 本月用量、消耗速率、预计耗尽时间与冷却/耗尽时间;`POST /api/channels/capacity` 手动触发一次同步;渠道详情里直接展示这些数据并带「刷新容量」按钮。限流 / 额度不足 / 平台排队时不再等待或重试同一渠道:立即冷却并切换,Qoder 与 ZCode 闲时排队都按上游给的等待/重置时间冷却。

## 计费

- 在「计费」页维护模型价格(元/1M tokens),模型名支持 `*` 前缀通配(如 `gpt-*`);精确命中优先,其次取最长通配前缀,单独的 `*` 为兜底价(匹配一切、优先级最低)
- 价格表为空时(全新部署)启动会自动导入一份内置默认价格:源自 [LiteLLM 价格表](https://github.com/BerriAI/litellm/blob/main/model_prices_and_context_window.json) 的 210 个主流 chat 模型官方刊例价(快照见 `crates/aikun-store/src/default_prices.json`),按汇率 7.2 折算为元;另含一条 `*` 兜底条目(输入 3 / 输出 7 元),快照未收录的模型按此计费。它们是售价基准而非渠道成本价,导入后可在「计费」页修改;只要表中已有任意条目就不会再导入
- 成功的请求按用量折算费用记入 `request_logs.cost`,并从用户余额中同步扣除(日志与扣费同一事务);无任何价格匹配(兜底条目也被删除)的模型按 0 元记账。金额在库中一律为**整数微元**(1 元 = 1,000,000 微元,单请求费用常小于 1 分,按分取整会让大量请求免费),累加/扣减无浮点漂移;对外 API 与前端展示仍为元
- 缓存 token 单独计价:每条价格可设可空的缓存价(`cached_price`,元/1M tokens),留空时缓存 token 按输入价计。OpenAI 的 `prompt_tokens` 含命中缓存部分,会按 `prompt_tokens_details.cached_tokens` 拆出;Anthropic 的 `cache_read_input_tokens` 按缓存价、`cache_creation_input_tokens`(写缓存)按输入价计。缓存用量记入 `request_logs.cached_tokens`
- 余额为用户级。**余额 ≤ 0 时请求在入口被拒绝**(HTTP 402,`insufficient_quota`),充值后自动恢复;在途请求不预留余额,单个请求可能扣成负数(用量先发生、费用后结算,属有意取舍)。充值/扣减由管理员在「用户」页手工调账,流水在「计费」页可查;用户本人在「钱包」页查看余额、近 30 天消费分析(趋势图、模型消费分布),以及当前在售模型的只读价格(通配价按具体模型展开;密钥的模型白名单不在这张表里过滤)
- **兑换码**:管理员在「计费」页批量生成(面值、批次、可选过期时间,库中只存哈希、明文仅生成时可见一次,可禁用未使用码);用户在「钱包」页输入兑换码充值,核销与加余额同一事务,同一用户连续兑换失败 5 次限流 10 分钟
- 请求明细按 `AIKUN_LOG_RETENTION_DAYS`(默认 30 天)保留;**清理前会按 (用户, 日) 聚合进 `usage_daily` 永久保留**,保留期过后余额仍可对账(Σ充值 − Σ消费)

## 性能与容量

瓶颈在上游渠道而不在网关。存储是 PostgreSQL。2026-12-10 在 PostgreSQL 18 上的测量(12 核 Apple M6,node v26.14.0,release 二进制,mock 上游零延迟,非流式请求,含完整计费链路;数据库在局域网另一台机器上,连接池用默认的 16):并发 10 / 50 / 100 / 200 分别 **905 / 945 / 891 / 939 QPS**,并发 50 时 P50 50.2ms / P99 84.7ms。吞吐从并发 10 起就不再随并发上升:每个请求都要在连接池上做几次数据库往返,并发再高只是在排队。作为参照,更早的嵌入式 SurrealKV 上并发 50 约 576 QPS(完整数字见 `CHANGELOG.md` [0.6.0])。计费事务随响应落库、不异步丢账的取舍不变。复现方法:`cargo build --release` 后设置 `AIKUN_TEST_DATABASE_URL`(指向测试库),运行 `node scripts/bench.js`。

## 数据与升级

- 存储是 **PostgreSQL**(`postgres://`,开发与测试基于 18)。连接串、表所在的 schema 与连接池大小见配置表。表结构以带序号的迁移文件随二进制发布(`crates/aikun-store/src/postgres/migrations/`),启动时自动应用并记录在库内的 `schema_migrations` 表。
- 网关到数据库的连接**不加密**:驱动没有启用 TLS,连接串里的 `sslmode` 不生效。请让数据库与网关同机或在可信网络内;跨不可信网络时在中间加 TLS 代理。
- 时间戳全部由网关进程的时钟写入,SQL 里不依赖数据库时钟,过期判断与按日聚合同理。
- 备份与恢复用 `pg_dump` / `pg_restore`:

  ```bash
  pg_dump -Fc -d aikun -f aikun-$(date +%F).dump                  # 备份
  pg_restore -d aikun --clean --if-exists aikun-YYYY-MM-DD.dump   # 恢复(先停网关)
  ```

- 降级保护:库里的迁移版本比二进制新,或某个已应用的迁移文件被改动过(校验和不一致)时,拒绝启动,防止旧代码读错新格式的数据。
- **从 0.8.0 及更早(SurrealDB)升级**:迁移工具 `aikun-migrate` 把 SurrealDB 里的存量数据搬到 PostgreSQL。源库只读;搬完逐表、逐行、逐字段对账,全部一致才报成功。先停掉旧网关再搬——旧网关还在写的话,它后来写进去的数据不会出现在新库里。然后:

  ```bash
  AIKUN_SURREAL_URL=ws://主机:8000?ns=aikun&db=aikun&user=...&pass=... \
  AIKUN_DATABASE_URL=postgres://用户:口令@主机:5432/aikun \
  cargo run --release -p aikun-migrate -- copy --out /安全目录/snapshot
  ```

  (Docker 镜像里自带这个工具:`docker compose run --rm --entrypoint aikun-migrate aikun copy …`,并把 `AIKUN_SURREAL_URL` 一并注入。目标 schema 里已经有数据时要加 `--replace`,它会先清空目标 schema 的全部表。)

  对账通过后,把网关的 `AIKUN_DATABASE_URL` 换成上面的 PostgreSQL 地址、删掉 `AIKUN_SURREAL_URL`,启动新版本。微元余额、密文渠道 key、日志明细等全量搬运,旧 uuid 等 ID 不变(管理面展示与软引用零翻译)。`--out` 留下的快照目录含渠道密文与口令哈希,用完请删除。还在 0.5.x(SQLite)上的:先检出 `v0.8.0`,用当时的迁移工具(`cargo run --release -p aikun-migrate`)搬到 SurrealDB,再按上面的步骤走。细节见 [docs/postgres-migration.md](docs/postgres-migration.md)。

## 发布

推送 `v*` 标签即可触发 GitHub Action,使用 `cargo zigbuild` 交叉编译六个目标、自动创建 Release,并构建多架构 Docker 镜像推送到 GHCR:

```bash
git tag v0.1.0
git push origin v0.1.0
```

## 许可证

**AGPLv3 + 商业双授权**(LICENSE 文件为 [GNU Affero General Public License v3](LICENSE) 全文):

- ✅ **开源使用免费**:可自由使用、修改、分发,但二次开发必须以 AGPLv3 开源并署名;通过网络提供服务同样触发开源义务(覆盖 SaaS 场景,最严格的 copyleft)
- 💼 **商业/闭源使用需单独授权**:如果贵司的商用场景无法履行 AGPLv3 的开源义务(例如闭源分发或私有化部署二次开发),请联系作者购买商业许可证——联系方式见 GitHub 主页

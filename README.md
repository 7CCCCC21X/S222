# 价差雷达 · Predict × Polymarket

扫描 [Predict](https://predict.fun) 和 [Polymarket](https://polymarket.com) 上**同一个问题**的市场，找出两边的价差，
并算出扣除手续费、按真实盘口深度能锁定多少利润。Rust 写的单个二进制，前端内嵌其中，一条 Dockerfile 即可部署到 Railway。

![仪表盘截图](docs/screenshot.png)

## 怎么找出有价差的市场

**1. 精确配对，不靠标题猜。** Predict 的市场接口（`GET /v1/markets`）里每个市场都带一个
`polymarketConditionIds` 字段，直接给出同一问题在 Polymarket 上的 condition id。拿它去 Polymarket 的
Gamma 接口（`GET /markets?condition_ids=…`）就能取到对应市场、它两个结果的 token 和手续费参数。
写这段时 Predict 约 1.6 万个开放市场里有 1.2 万个能这样配上。两边"第一个结果"是否对应，会再用结果名称核对一遍
（`Over 2.5` 对 `Over`、`UTAH` 对 `Utah`）；万一顺序相反会自动取另一个 token，名称完全对不上的按顺序对齐并在界面上标注。

**2. 每轮先取两边的买一卖一。** 默认每 15 秒一轮，全部走批量接口：Predict `GET /v1/markets/quotes`（一次 500 个市场），
Polymarket `POST /prices`（一次 250 个 token）。1.2 万对市场一轮约 2–3 秒。

**3. 看盘口有没有交叉。** 一份 Yes 加一份 No 到期必然兑付 $1，所以只要"这边买 Yes + 那边买 No"的总成本低于 $1 就是锁定利润。
两边盘口都按 Yes 计价，买 No 的价格 = 1 − 对方的 Yes 买价。两个方向都算：

| 方向 | Yes 腿 | No 腿 |
| --- | --- | --- |
| Predict 买 Yes + Polymarket 买 No | Predict 卖一 | 1 − Polymarket 买一 |
| Polymarket 买 Yes + Predict 买 No | Polymarket 卖一 | 1 − Predict 买一 |

`净价差 = 1 − Yes 腿含费成本 − No 腿含费成本`

**4. 对净价差为正的市场再拉完整盘口。** 第一档有价差不代表能成交多少，所以沿两边盘口逐档往下吃，直到下一份不再赚钱为止，
得到可成交份数、需要本金、可锁定利润、收益率，以及按到期日折算的年化（资金要锁到结算，年化比绝对利润更能说明值不值得做）。

**5. 手续费按两边官方公式计入**（两边挂单方都不收费）：

| 平台 | 吃单手续费 | 备注 |
| --- | --- | --- |
| Predict | `费率 × min(p, 1 − p) × 份数`，费率取市场的 `feeRateBps`（目前 2%） | 买入时从到手份数里扣，所以按"到手一份的真实成本"折算 |
| Polymarket | `份数 × 费率 × p × (1 − p)`，费率取市场的 `feeSchedule.rate` | 因品类而异：0（地缘政治等）、0.01（经济、加密等）、0.05（体育、金融、选举等） |

**6. 挂单对冲的保本价。** 在 Predict 挂单（免手续费）成交后去 Polymarket 吃单对冲：
挂买不亏的最高价 = `1 − Polymarket 买 No 的含费成本`，挂卖不亏的最低价 = `Polymarket 买 Yes 的含费成本`。

## 页面上有什么

- **四种视图**：吃单套利（按可锁定利润 / 年化排序）、挂单对冲（保本价、挂单空间）、中间价差，以及 **Predict 独立**（只在 Predict 上有、Polymarket 没有对应的市场）。每个视图都有可排序的「积分 PP/时」一列。
- **筛选**：搜索、分类、比赛盘、到期范围、只看积分已激活、每小时积分下限、利润 / 年化 / 成交额等下限。筛选条件保存在网址里，可以直接收藏或分享。
- **概览卡片**：符合当前筛选的市场数、可锁定的机会数、利润合计、需占用本金、最高年化。卡片、图和列表说的是同一批市场。
- **价差分布图**：每个点是一个市场，横轴 Polymarket 价格、纵轴 Predict 比它贵多少；扣费后仍可套利的点高亮，悬停看数值，点击看详情。
- **市场详情**：两个方向的逐项拆解、逐档成交曲线（两条线之间的面积就是利润）、两边实时盘口、两边历史价格、这个机会持续了多久，以及直达两个平台的链接。
- **中文标题**：右上角切换「中文 / EN」，选择记在浏览器里。

### 过滤比赛盘，优先看远期市场

配上对的市场里大约八成是**单场比赛**的盘口（某场球赛的胜负、让分、大小球、角球数、精确比分，电竞的单局对战等）。
它们几天内就结算，开赛后价格跳得快，表面上的价差大多转瞬即逝，是列表里主要的噪音。判断依据是 Polymarket 给这类市场标注的开赛时间
（`gameStartTime`）；赛季冠军、MVP 这类体育远期盘没有开赛时间，不受影响。

| 选项 | 取值 | 默认 |
| --- | --- | --- |
| 比赛盘 | 全部隐藏 / 只隐藏进行中的 / 全部显示 | **全部隐藏** |
| 到期 | 不限 / 7 天以上 / 30 天以上 / 90 天以上 / 7 天以内 / 自定义起止天数 | 不限 |

写这段时，1.27 万对市场在隐藏比赛盘后剩约 2,800 对。想看回全部，把「比赛盘」改成「全部显示」即可。

### Predict 独立市场

Predict 上开放、但没有标注 Polymarket 对应市场的问题（写这段时约 1,900 个）。没有可比的另一边，所以这个视图只列它自己的买卖报价、
买卖价差、24 小时成交额、流动性和挂单积分，点开能看盘口和历史价格。其中绝大多数是 5 分钟 / 15 分钟 / 一天一期的加密货币涨跌轮次，
默认不显示（勾「包含涨跌轮次」可以看），剩下约 150 个是真正的独立题目。

### Predict 积分（PP）

Predict 给一部分市场开了奖励期：期内每小时发放固定数量的积分（Predict Points，PP），由符合条件的挂单分享。
「积分已激活」就是指奖励期正在进行。写这段时配对市场里约 2,500 个、独立市场里约 140 个处于奖励期，
多数是每小时 5–100 PP，少数到几千；其中约一半是比赛盘，默认被「比赛盘：全部隐藏」挡住，列表底部会写明隐藏了多少个，点「显示」即可放出来。

| 筛选 | 作用 |
| --- | --- |
| 只看积分已激活 | 只留奖励期正在进行的市场 |
| 积分 ≥ N PP/时 | 只留当前奖励期每小时发放不少于 N 的市场 |

「积分 PP/时」一列下面写的是计分条件，两项都读自 Predict 的市场接口：

- **价差上限**（`spreadThreshold`，多数市场 6¢）：买一和卖一相差超过它时，这个市场暂停计分。此时列表里会标「⚠ 现价差 …，超过 …」。
- **最低份数**（`shareThreshold`，多数市场 100 份）：单笔挂单少于它不计分。

如果已经排好了下一期，会在下面再写一行，例如「12-02 15:15 起 500 PP/时」：比赛盘在开赛时通常会切到高得多的一期。
点开市场可以看到本期截止时间。奖励期和门槛随市场目录每 15 分钟更新一次（`CATALOG_REFRESH_SECS`），比赛改期时这里可能晚这么久才跟上。
积分怎么在挂单之间分配由 Predict 决定，这里只展示它公布的发放量和门槛，不估算你能分到多少。

### 中文标题

用的是 Predict 官方的翻译接口（`GET /v1/categories/{slug}/translations?languages=zh-CN`），标题和结果名称（是 / 否、球队名）都会翻译。
Polymarket 没有翻译，两边是同一个问题，所以共用一份。服务启动后在后台逐个事件抓取，正在看的行优先，全部补齐大约需要 6 分钟；
还没抓到的先显示英文原文。鼠标悬停在标题上、或者点开详情，都能看到英文原文，方便和平台页面核对。

**搜索**中英文都能用，匹配范围是每个市场自己的问题（两种语言）加上它所属事件的标题，所以可以直接把 Predict 页面上的事件名
（例如「2028年民主党总统候选人」）粘进来，列出这个事件下的全部市场。多个词用空格分开，要求全部出现；
中文和数字、英文之间有没有空格不影响匹配（Predict 的翻译写作「2028 年」，页面标题写作「2028年」）。
中文标题抓完之前，中文搜索只能找到已经抓到的部分，页面会提示还剩多少。

搜索框也认**网址**：把 Predict 或 Polymarket 的页面地址整段粘进来即可。
`predict.fun/zh-cn/market/{事件}` 和 `polymarket.com/event/{事件}` 列出这个事件下的全部市场，
`polymarket.com/event/{事件}/{市场}` 只列出那一个；网址后面带的 `?…` 参数会被忽略，也可以在网址后面再加词缩小范围。

搜索不会悄悄漏掉结果：搜到的市场如果被其他筛选条件（比赛盘、积分、到期……）挡住，表格下方会写「这个搜索共找到 N 个，另外 M 个被其他筛选条件挡住」，
点「全部显示」就只按搜索列出；如果它在另一个视图里（配对市场 / Predict 独立），也会指过去。

Predict 对少数市场没有给出可用的翻译（写这段时约 3%，主要是部分电竞对局），这些会一直显示英文。新上市的市场通常稍后才有翻译，
所以还缺翻译的事件会隔一段时间再问一次（15 分钟、1 小时、4 小时，之后每天一次）。

## 部署到 Railway

1. **准备 Predict API Key。** 主网每个请求都要带 Key：到 <https://developers.predict.fun> 新建应用并生成一个（免费）。Polymarket 的行情接口不需要 Key。
2. **新建项目。** Railway 控制台 → New Project → GitHub repo → 选择本仓库。接着选 **Add Variables**（先配变量、再部署）。
3. **配置变量并部署。** 添加变量 `PREDICT_API_KEY`，值为第 1 步的 Key，然后点画布上方的 **Deploy**。仓库根目录有 `Dockerfile`，Railway 会自动用它构建，首次约 5 分钟。
4. **开放访问。** 服务的 Settings → Networking → Generate Domain，得到一个 `*.up.railway.app` 网址。
5. （可选）Settings → Deploy 里把 Healthcheck Path 设为 `/healthz`，之后每次发版都会等新版本就绪再切流量。

没配 Key 时网站也能打开，页面会直接提示缺什么、怎么补。服务启动后约一分钟翻完全部市场目录，期间页面会边加载边显示。

> 仓库里没有 `railway.toml`：Railway 已弃用这种"Config as Code"文件，新建的服务不再读取它。构建方式完全由 `Dockerfile` 决定，端口由 Railway 注入的 `PORT` 决定。

### 环境变量

| 变量 | 默认值 | 说明 |
| --- | --- | --- |
| `PREDICT_API_KEY` | 无（主网必填） | Predict API Key，作为 `x-api-key` 请求头发送 |
| `PORT` | `8080` | 监听端口，Railway 会自动设置 |
| `SCAN_INTERVAL_SECS` | `15` | 行情刷新间隔（5–3600 秒） |
| `CATALOG_REFRESH_SECS` | `900` | 重建市场配对目录的间隔（60–86400 秒） |
| `DEPTH_PAIRS_LIMIT` | `300` | 每轮最多为多少个有价差的市场拉完整盘口（10–500） |
| `TRANSLATE_TITLES` | `true` | 是否抓取 Predict 的中文标题；设为 `false` 可省下这部分请求，页面只显示英文原文 |
| `PREDICT_API_BASE` | `https://api.predict.fun` | 改成 `https://api-testnet.predict.fun` 可不带 Key 连测试网（价格不是真实市场，仅用于检查部署） |
| `POLYMARKET_GAMMA_BASE` / `POLYMARKET_CLOB_BASE` | 官方地址 | 一般不用改 |
| `RUST_LOG` | `info` | 日志级别，例如 `info,spread_radar=debug` |

请求量：默认配置下每轮约 30 次 Predict 报价请求（交易类限额内，约 120 次/分钟）和 50 次 Polymarket 请求；
目录每 15 分钟翻一遍约 160 页，并会按接口返回的 `RateLimit-*` 响应头自动放慢。中文标题每个事件抓一次，
最多只用普通类限额的四分之一，抓完就停，之后只补新上的市场。新申请的 Key 的默认限额足够用。

## 本地运行

```bash
export PREDICT_API_KEY=你的Key
cargo run --release
# 打开 http://localhost:8080
```

或者用容器：

```bash
docker build -t spread-radar .
docker run --rm -p 8080:8080 -e PREDICT_API_KEY=你的Key spread-radar
```

## 接口

页面用的 JSON 接口也可以直接调用：

| 接口 | 说明 |
| --- | --- |
| `GET /api/status` | 扫描状态、目录规模、全局汇总、已翻译的市场数 |
| `GET /api/pairs` | 配对市场列表，返回符合条件的行和它们的汇总。参数：`sort`（`profit` `net` `roi` `apy` `cost` `gap` `maker` `days` `predict_volume` `poly_liquidity` `reward`）、`order`、`limit`、`offset`、`q`、`groups`、`matches`（`all` `pregame` `none`，默认 `all`）、`min_days`、`max_days`、`min_profit`、`min_net`、`min_apy`、`min_maker`、`max_width`、`min_predict_volume`、`min_poly_liquidity`、`rewarded`、`min_reward`、`crossed`、`two_sided`、`resolving`、`points`、`lang` |
| `GET /api/pairs/{id}` | 单个市场：两边实时盘口、两个方向的逐档成交结果（`id` 为 Predict 市场 ID） |
| `GET /api/pairs/{id}/series?range=1d\|1w\|1m` | 两边各自的历史价格 |
| `GET /api/solo` | Predict 独立市场列表。参数：`sort`（`predict_volume` `predict_liquidity` `reward` `width` `mid`）、`order`、`limit`、`offset`、`q`、`groups`、`min_predict_volume`、`max_width`、`rewarded`、`min_reward`、`two_sided`、`rounds`、`resolving`、`lang` |
| `GET /api/solo/{id}` | 单个独立市场的实时盘口 |
| `GET /api/solo/{id}/series?range=1d\|1w\|1m` | 它的历史价格 |
| `GET /api/titles?lang=zh` | 全部配对市场的标题（图表悬停用） |
| `GET /healthz` | 存活检查 |

价格都是 0–1 之间的小数（0.62 即 62¢），金额单位为美元。每行的 `reward` 是正在进行的奖励期
（`rate` 每小时积分、`ends` 截止时间、`max_spread` 价差上限、`min_shares` 最低份数、`counting` 现在的价差是否在上限内），没有奖励期时为 `null`；
`reward_next` 是已排好的下一期。`rewarded=1` 只留有奖励期的市场，`min_reward=100` 只留每小时不少于 100 PP 的。
汇总里的 `rewarded`、`reward_rate` 是符合条件的积分市场数和它们的每小时积分合计，`hidden_matches` / `hidden_rounds` 是只因为比赛盘 / 涨跌轮次的设置而没有列出的数量。

`q` 是搜索：空格分开的词要全部出现在市场的问题（中英文）、事件标题或事件代号里；其中的 `predict.fun` / `polymarket.com` 网址按路径末段的事件或市场代号精确匹配。
带 `q` 时，`found` 是搜索本身找到的数量（不计其他筛选），`elsewhere` 是另一类市场里符合同一搜索的数量。

每行同时带英文原文 `title` 和中文 `title_zh`（还没翻译时为 `null`）；
`lang=zh` 只是告诉服务端优先去抓这些行的翻译。接口本身不带默认筛选，页面上「隐藏比赛盘」的默认值是页面自己加的 `matches=none`。

## 代码结构

```
src/arb.rs         纯计算：手续费、双向净价差、逐档吃单、保本价、结果对齐
src/predict.rs     Predict REST 客户端（目录、报价、盘口、历史、翻译）
src/polymarket.rs  Polymarket Gamma + CLOB 客户端
src/http.rs        公用 HTTP：重试、限流门、容错解析
src/model.rs       配对、独立市场、快照、汇总
src/scanner.rs     后台循环：建目录、扫行情、记历史
src/translate.rs   后台循环：抓中文标题，正在看的优先
src/api.rs         HTTP 接口与内嵌的前端文件
src/tests.rs       端到端测试：本地模拟两个平台，把扫描器和接口完整跑一遍
web/               仪表盘（原生 JS，无构建步骤，编译进二进制）
```

`cargo test` 不需要联网。

## 用之前要知道的

- **结算规则可能不完全一样。** 配对来自 Predict 自己的标注，问题文本基本逐字相同，但两边的结算来源、争议流程是各自独立的，下单前请自己对一遍规则。
- **两条腿不能原子成交。** 先成交的一边在另一边补上之前是裸露的；价差小、盘口薄的时候尤其要注意。
- **资金占用。** 本金分别锁在 BNB Chain（USDT）和 Polygon（USDC）上直到结算，很多机会绝对利润不小但年化很低，所以列表里同时给出了年化。
- **没算进去的成本。** 最小下单量、gas、跨链与出入金、USDT/USDC 汇差都没有计入。
- **到期日取自 Polymarket 标注**，实际结算可能更早或更晚，年化只是估算。过了到期日还在交易的市场显示为「待结算」。
- **中文标题是 Predict 的机器翻译**，个别措辞会有出入，下单前以英文原文和平台上的规则为准。
- 历史记录只存在内存里，服务重启后从头累计。本项目只读取公开行情，不下单，不构成投资建议。

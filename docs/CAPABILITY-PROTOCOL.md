# EDITH 能力协议（第 1 版）

EDITH 是大脑；**能力**是它的四肢：耳朵、嘴、手、聊天渠道、桌面客户端、远程设备、机器人硬件……
大脑只有**一个接口：本机套接字**。所有能力都从它连进来、都是**一级能力**，和大脑之间是一条**双向、实时**的连接：

- 能力可以**主动**把内容推给大脑（听到一句话、收到一条消息、看到一个画面、一个文件变了），也可以交给大脑一件事等它的回答；
- 大脑让能力**做动作**，并把**干活的过程实时**推给关心的能力（边想边说的语音、边写边显示的界面）。

这和 MCP 不同：MCP 只能由大脑去调用工具，服务端没法主动对大脑说话。MCP 服务不走这个协议：大脑直接读 `.mcp.json` 连（[§9](#9-mcp-服务)）。

本文档是开放的：任何语言、任何人都可以照着写一个能力。示例见 [`examples/`](../examples)（Python 标准库，几十行）、
[`tests/fake/cap.py`](../tests/fake/cap.py)。共用的工具——WebSocket 中转、共享设备——在
[edith.tools](https://github.com/integemjack/edith.tools)，也是照这份协议写的、不用大脑的代码，大脑要用时自己下载（[§8.4](#84-共用的工具edithtools)）。

---

## 1. 传输：大脑的套接字

**大脑只有这一个接口**，网络（WebSocket、HTTP、MQTT、串口、蓝牙……）都由能力自己去接（比如 edith.tools 的 WebSocket 中转
替每个远程客户端各开一条连接进来）。

- 每个在跑的大脑在 `127.0.0.1` 的随机端口上等。连上后**第一行**先报令牌：
  `{"jsonrpc": "2.0", "method": "auth", "params": {"token": "…", "as": "…（可选）"}}`，认不出就断开。之后 EDITH 发 `initialize`（[§3.1](#31-initializeedith--能力请求)）。
- **令牌定了你是谁、能做什么**（[§8.1](#81-权限permissions)）：
  - **专用令牌**：大脑起配置里的能力程序（[§3](#3-生命周期)）时每个发一个，在环境变量 `EDITH_ACCESS`（`127.0.0.1:端口`）、`EDITH_ACCESS_TOKEN` 里。
    拿它连进来的**名字就是配置里的名字**（别人抢不走；已经连着时再连回 `-32006`），权限按配置的 `permissions`；
  - **中转**：能力替别人开的连接（edith-websocket 替每个远程客户端）用自己的专用令牌加 `as`：名字是 `<能力名>-<as>`，
    权限是 `permissions.relay`（默认收窄，而且不会比替它中转的能力大）；
  - **主令牌**：写在 `~/.edith/instances/<目录的键>-<进程号>.json`（只有本用户能读，[§8.2](#82-在跑的大脑instances)），给本用户自己开的程序
    （终端 `edith attach`、桌面端……）：什么都能做，名字用它报的，但不能用配置里能力的名字（重了加 `-2`）。
- **不想自己找登记、报令牌的**（桌面端、经 SSH 的远程界面）：起 `edith attach --stdio <目录>`，它的标准输入 / 输出就是这条连接，
  收到的先是一句通知 `here`、接着是 `initialize`（令牌它报好了）；没有大脑在跑就起一个，出错写在标准错误里。界面不用能力的动作、
  也不自己感知什么时，`actions`、`senses` 都留空：只看事件的连接不写进系统提示，一开一关不会让前缀缓存作废。
  - `here` 里 `"moves": true`：这条连接能换目录（省得再登录一次 SSH）。发一行通知
    `{"jsonrpc": "2.0", "method": "attach", "params": {"dir": "~/别的目录"}}`（这行不转给大脑，不能超过 8 KB），前面说的都送到以后断开这个大脑、
    接上那个目录的，再来一句 `here`，后面收到的就都是新大脑说的（从 `initialize` 开始）。没有 `here` 的是旧版本，断开重连。
- **一条连接就是一个能力**。一个程序可以开好几条（每条一个能力）：中转、设备服务就是这样替别人连进来的。
- 消息**一行一条 JSON**（UTF-8，以 `\n` 结尾；JSON 里的换行要转义成 `\n`，不能有裸换行）。空行忽略；不是 JSON 的行 EDITH 回 `-32700` 并记日志。
- 日志：大脑起的程序，标准输出、标准错误都记进 `~/.edith/projects/<工作目录>/logs/<能力名>.log`（`edith -v` 时也打到终端）；也可以发 `log` 通知。

## 2. 消息格式：JSON-RPC 2.0

两个方向都可以发**请求**（带 `id`，要回话）和**通知**（不带 `id`，不回）。各自编号，互不相干。

```json
{"jsonrpc": "2.0", "id": 7, "method": "sense", "params": {"text": "明天几点开会？"}}
{"jsonrpc": "2.0", "id": 7, "result": {"session": "…", "disposition": "started", "turn": "a1b2c3d4e5f6"}}
{"jsonrpc": "2.0", "id": 8, "error": {"code": -32602, "message": "要给 text"}}
{"jsonrpc": "2.0", "method": "event", "params": {"session": "…", "turn": "…", "type": "text", "at": 1766390400000, "data": {"text": "好"}}}
```

- 事件的 `at`：发出的时间（Unix 毫秒，按大脑那台的钟）。
- `id`：数字或字符串，原样带回。EDITH 发出的 `id` 是数字。
- 回话的顺序不一定和请求的顺序一样（EDITH 同时处理多个请求；`ask` 要等一轮做完才回）。
- 不认识的通知：忽略。不认识的请求：回 `-32601`。

### 错误码

| 码 | 意思 |
|---|---|
| -32700 | 不是 JSON |
| -32600 | 不是合法的 JSON-RPC 消息（或者能力发了 `initialize`——握手由 EDITH 发起） |
| -32601 | 没有这个方法 |
| -32602 | 参数不对（缺 `text`、`urgency` 取值不认识……） |
| -32603 | 内部错误（写不了存档、能力已经断开……） |
| -32001 | 还没握手：EDITH 的 `initialize` 回话之前发来的请求（`ping` 除外） |
| -32002 | 没有这个会话 |
| -32003 | 大脑用哪个模型还没设（`~/.edith/config.json`） |
| -32004 | 被停下了（动作被取消、等的那一轮被停下） |
| -32005 | 设备忙：共享设备正被别的大脑占着，`error.data.holder` 是占着它的大脑 `{id, workspace}`（[共享设备](https://github.com/integemjack/edith.tools/blob/main/docs/DEVICES.md)） |
| -32006 | 没有权限：这条连接的令牌不许做这件事（[§8.1](#81-权限permissions)）；或这个名字已经连着 |

## 3. 生命周期

```
EDITH                                  能力
  │ ── 起程序（给 EDITH_ACCESS / _TOKEN / EDITH_CAPABILITY）▶ │   配置里的才有这一步
  │ ◀──────────── 连进套接字、第一行 auth ── │
  │ ── initialize（请求）──────────────────▶ │
  │ ◀───────────── 回话：我能感知 / 能做什么 ── │
  │ ── initialized（通知）─────────────────▶ │
  │ ◀═══════════ 双向自由收发 ═══════════════▶ │
  │ ── shutdown（通知）、关连接 ─────────────▶ │  大脑起的程序 3 秒内自己退出，否则被结束
```

**配置里的能力**（[§8](#8-配置capabilitiesjson)）：大脑起它的程序，环境变量里给 `EDITH_ACCESS`、`EDITH_ACCESS_TOKEN`、
`EDITH_CAPABILITY`（它的名字）、`EDITH_WORKSPACE`（工作目录），等它用这个令牌连进来（最多 30 秒；程序起不来、退出码不是 0 都算没接上）。
程序可以一直开着（它就是那个能力），也可以让别人替它连进来后自己退出、退出码 0（比如共享设备的启动器）。

### 3.1 `initialize`（EDITH → 能力，请求）

```json
{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
  "protocolVersion": "1",
  "brain": {"name": "EDITH", "version": "0.1.0", "model": "qwen-max", "id": "3f9a0c1b2d4e5f60", "workspace": "/Users/me/project"},
  "name": "ear",
  "focus": "5d0c…（焦点会话的 id，可能是空字符串）",
  "grant": {"sense": true, "ask": true, "sessions": "all", "events": true, "tools": "all"}
}}
```

- `brain.id`：这个大脑的 id（工作目录的键，同一个目录重启后不变）；`brain.workspace`：它管的目录。连着几个大脑的能力（共享设备）靠它分清是谁。
- `name`：大脑给它定的名字（专用令牌：配置里的名字；中转：`<能力名>-<as>`）；空字符串是主令牌的连接，用回话里报的。它的动作在模型那里叫 `<名字>__<动作名>`。
- `grant`：这条连接的权限（[§8.1](#81-权限permissions)）。越权的请求回 `-32006`。
- `focus`：现在的焦点会话（[§5](#5-会话与焦点)）。
- `early: true`（2026-12-27）：回了话不用等 `initialized`，紧接着就能发请求，EDITH 登记好了再办（远程少等一趟来回）。没有这一项的是旧版，要等 `initialized`，等不及的回 `-32001`。
- `once: true`（2026-12-27）：`sense` 认 `once`（同一句不说两遍）和 `at`（改了重发），见 [§4.1](#41-sense主动推内容请求或通知)。

能力回话（30 秒内，否则 EDITH 当它没起来）：

```json
{"jsonrpc": "2.0", "id": 1, "result": {
  "protocolVersion": "1",
  "capability": {"title": "耳朵", "version": "1.0", "description": "本机麦克风，听到一句就交给大脑"},
  "senses": [{"kind": "speech", "description": "用户说的话（已经转成文字）"}],
  "actions": [
    {"name": "listen", "description": "开始 / 停止听", "parameters": {"type": "object", "properties": {"on": {"type": "boolean"}}, "required": ["on"]},
     "timeoutSeconds": 30}
  ],
  "receives": ["text", "done"],
  "sessions": "all"
}}
```

| 字段 | 必填 | 说明 |
|---|---|---|
| `protocolVersion` | 是 | `"1"` |
| `capability.title` / `version` / `description` | 否 | 给人和模型看的名字、版本、一句话 |
| `senses` | 否 | 会主动传来什么：`[{kind, description}]`。`kind` 是自己定的词（`speech`、`message`、`vision`、`file`、`sensor`……），写进模型看到的来源里 |
| `actions` | 否 | 能做的动作：`[{name, description, parameters, timeoutSeconds?, readOnly?, sessions?, always?, exclusive?, holds?, releases?}]`。`readOnly: true`：不改东西（只读权限的一轮也能用）；`sessions`（会话 id 的列表）：只给这几段会话用，别的会话看不到、硬调也拒绝（如 Friday 助手管会话的工具只给助手那段；换了用 `capability.update`）；`always: true`（要和 `sessions` 一起写）：不按需加载、一直给那几段会话（能力的动作平时要模型先 `load_tools` 取回；为用这些动作开的会话不用多占一轮，2026-11-26）；`name` 只能是字母、数字、`-`、`_`（不合规的忽略）；`parameters` 是 JSON Schema（同 OpenAI 的工具参数）；`timeoutSeconds` 默认 600；后三个标记给[共享设备](https://github.com/integemjack/edith.tools/blob/main/docs/DEVICES.md)的仲裁用 |
| `receives` | 否 | 要收哪些事件（[§7](#7-事件event)）；`["*"]` 是全部，不写是都不要 |
| `sessions` | 否 | `"all"`（默认）：所有会话的事件；`"focus"`：只要焦点会话的 |
| `name` | 否 | 叫什么：只对主令牌的连接有用（不写是 `client`；重名的、和配置里能力重名的 EDITH 加 `-2`、`-3`……）；专用令牌、中转的名字由大脑定，这里写的不管 |
| `approves` | 否 | `true`：它能替用户批准（[§6.5](#65-approve请求)）。只有全权的连接会被问 |
| `asks` | 否 | `true`：它能替用户答题（[§6.5.1](#651-question请求)）。只有全权的连接会被问；它交来的话那几轮才给模型 `ask_user` |
| `secrets` | 否 | `true`：它能让用户填密钥（[§6.5.2](#652-secret请求)）。只有全权的连接会被问；它交来的话那几轮才给模型 `request_secret` |
| `offers` | 否 | `true`：它会显示「可以接着做」的卡片。只认全权的连接；它交来的话那几轮才给模型 `offer_next`（`{text, apart?}`：做完这一轮，还能接着做哪一块）。说了的写在 `done` 的 `next` 里（[§7](#7-事件event)），也照普通的工具调用存进历史。话里说了「要接着做就说一声」、没调工具的，大脑交付完单独再问它一句是哪一块（不给用户看、不进历史）：问出来的一样推 `tool`、`result` 事件、写进 `done.next`，存档里记在这一轮最后那条回答的 `x_edith_next`（工具的参数）上。用户点了，把那句当普通的话交来就行；`apart` 的另建一段会话交过去 |
| `endpoints` | 否 | 它对外开的入口：`[{kind, url}]`（比如 `{"kind": "websocket", "url": "ws://127.0.0.1:52731"}`），EDITH 登记进 `instances/`，`edith instances` 列得出来 |
| `models` | 否 | 它能给出真地址的模型网址前缀（如 `["power://"]`）：`config.json` 里 `baseURL` 是这个开头的模型，每段请求前问它 `model.endpoint`（[§6.6](#66-modelendpoint请求)）。只认全权的连接 |
| `hooks` | 否 | 要它管的钩子时机：`PreToolUse` / `PostToolUse` / `UserPromptSubmit` / `Stop`，到时候问它 `hook`（[§6.7](#67-hook请求)）。只认全权的连接 |
| `utcOffset` | 否 | 用户那边比 UTC 快几分钟（界面报的，比如北京 480）。和这台机器不一样时记进 `~/.edith/utc-offset`：告诉模型的现在几点、额度几点恢复、定时任务的钟点、免打扰时段都照它；命令、日志还是机器的时区。最后连上的说了算。只认全权的连接 |
| `resident` | 否 | `true`：常驻、一直连着的（edith-friday 常驻的那份）：不算有人连着，`edith run --linger` 照样闲够了就退 |

模型的系统提示里会列出每个能力：名字、标题、有哪些动作、会主动传来什么。

### 3.2 `initialized`（EDITH → 能力，通知）

握手完了。之后两边都可以随便发。**在它之前能力发来的请求（`ping` 除外）回 `-32001`，通知不理。**

### 3.3 结束

- EDITH 退出、或这个能力被 `edith capabilities remove`：先发 `shutdown` 通知，再关连接；大脑起的程序 3 秒内没退就结束它。
  **连接断了就该自己退出。**
- 连接断了（程序崩了、退出了、网络中转那头走了）：EDITH 摘掉它的动作，等着它回话的请求立刻失败；配置里有它、`restart` 不是 `false` 时，
  1 秒后重起它的程序（还开着的先结束掉）；重起不成功等的时间每次翻倍，最多 60 秒。启动时就接不上的，2 秒后开始同样地重试。
  大脑刚起来时界面可能先连上：这时说的头一句等配置里的能力都有了结果才开始做（最多等 10 秒），不然钩子和它们的动作会漏掉这一句。

## 4. 能力 → EDITH

### 4.1 `sense`：主动推内容（请求或通知）

能力感知到了什么，推给大脑。做成请求能拿到「怎么处理的」，做成通知就不管了（出错只记日志）。

```json
{"jsonrpc": "2.0", "id": 5, "method": "sense", "params": {
  "text": "帮我把今天的会议纪要整理一下",
  "kind": "speech",
  "from": "小明",
  "urgency": "queue",
  "session": "focus"
}}
```

| 参数 | 必填 | 说明 |
|---|---|---|
| `text` | 是 | 内容（文字） |
| `kind` | 否 | 哪种感知（同 `senses` 里的 `kind`）。`"user"`：用户自己打的字（Friday 客户端、`edith attach`），交给模型时同终端里打的、不标来源——只有全权的连接能这样说，客人说了也照能力传来的标 |
| `from` | 否 | 说话的是谁（聊天渠道里的用户名、哪台设备……）。全权的连接说 `kind: "user"` 又带了 `from`：是**助手替用户转达的**（Friday 的助手发给会话的，`from` 是落款，如「助手」「Friday 个人助理 · SChat」）——交给模型时前面加一行说明（`edith.relayed`：「」里是用户原话，其余是助手的理解和建议、用户没点过头，不能当成用户已经拍板；同 Friday 的 relayNote）。落款以「· 用户已确认」结尾的是助手写的那句用户在卡片上点了「是 / 开始」才发的（`edith.confirmed`：用户看过、点了同意，可以当成用户的决定；Friday 仓库 qt/docs/ASSISTANT.md §19）；以「· 原话」结尾的是直达的用户原话，不加说明 |
| `urgency` | 否 | 急缓（[§4.3](#43-急缓urgency)），默认 `queue` |
| `session` | 否 | 交给哪个会话：会话 id（写开头几位也行，要唯一）、`"focus"`（默认）、`"new"`（在焦点会话的工作目录新开一个；没有焦点——`run --idle` 起的——在大脑的工作目录） |
| `mode` | 否 | 这一轮的权限模式（同 Friday）：`auto` 删除类、改系统的才问；`plan` 先给计划、照 EDITH 的规则问；`full` 都不问，访问本机 / 内网也不问（别的模式都问）。读敏感的文件什么模式都问。不写照 EDITH 的规则（[§6.5](#65-approve请求)） |
| `thinking` | 否 | 思考档位：`off` / `low` / `medium` / `high` / `xhigh` / `max`（后两样只有 Claude 自己的接口分得出，别的按 high 发；`ultra` 也按 high）；不写照 `config.json` |
| `engine` | 否 | 用哪个模型：`config.json` 的 `engines` 里的 id（[EDITH.md](EDITH.md#模型)）；不写用会话上选过的，没选过用默认的（`kind` 是 `user`、没给 `toolRounds` 时这段会话就定在它上面） |
| `team` | 否 | 工作方式：`workflow`（工作流；Friday 的 `ultra` 也认）或 `default`（原来的，需要时派子智能体）；不写照 `edith --workflow`，没有就是原来的（[EDITH.md](EDITH.md#子智能体与工作流)） |
| `toolRounds` | 否 | 这一轮主智能体最多连着调几轮工具（1–10，别的值不认）：到了就不带工具再请求一次、交付已有的结果（同 Friday 助手设置「每次最多调用工具几轮」，edith-friday 的助手会话用）；派的子智能体不受它管。不写照 EDITH 自己的上限 |
| `once` | 否 | 这一句的编号，自己定（最长 64 个字节，用 UUID 就行）。断开了不知道到没到：连上再拿同一个来，说过了的不再说，回 `disposition: "repeated"`（中间大脑被杀、换了一个也认得，编号跟着话存在档里）。没做成、什么也没留下的（钩子拦下、没有模型）不算说过。`note` 只在同一个大脑里认得。握手的 `once: true` 说明这个大脑会，没报的是旧的 |
| `at` | 否 | 改了重发：先从历史第几条分开（同 `sessions.branch`，原来的存成另一支），再交这句，一次做完；回话多一个 `branches`（同 `sessions.branches`）。会话在干活时不行。只认全权的连接，同样要大脑报了 `once` |
| `images` | 否 | 附的图片（这台上的路径）：模型能看图时随这段话一起给它（历史里只记路径，发请求时才读成 base64），看不了图的换成一句话 |

`mode`、`thinking`、`engine`、`team`、`toolRounds`、`images` 只认全权的连接（客人不能替自己放开审批，也不能拿这台的文件给模型看）；这一轮派的子 Agent 照着来，
干活时补充的话按那一轮开始时的；排着的话照交来时写的，除非交来之后又在这段会话上换了（`sessions.prefs`）：换了的那几样照轮到时选着的。

回话：

```json
{"session": "5d0c…", "disposition": "started", "turn": "a1b2c3d4e5f6"}
```

- `disposition`：`started`（会话闲着，马上开始一轮）、`interrupted`、`interjected`、`queued`、`noted`（见 [§4.3](#43-急缓urgency)）、`repeated`（`once` 说过了，什么也没做）。
- `turn`：这段话算在哪一轮（`noted`、`repeated` 没有，是 `null`）。拿它对上之后的事件。

模型看到的不是原话，而是标了来源的一段（能力能借此区分「谁在说」）：

```
（下面这段由能力「ear」（speech）传来，说话的是 小明）
帮我把今天的会议纪要整理一下
```

（措辞在提示词 `edith.input` / `edith.interjection` / `edith.note`，`~/.edith/Prompts/prompts-edith.md` 里可以改。）

### 4.2 `ask`：交一件事、等回答（请求）

参数同 `sense`（`urgency` 不能是 `note`）。**这一轮做完才回话**：

```json
{"session": "5d0c…", "turn": "a1b2c3d4e5f6", "disposition": "started",
 "answer": "整理好了，纪要在 notes/2026-10-24.md", "stopped": false, "error": null}
```

- `answer`：这一轮的最终回答；`stopped`：被停下（打断、`sessions.stop`）；`error`：出错的原因（模型连不上、额度用完……）。
- 这一轮的**所有事件**（[§7](#7-事件event)）都会推给发起 `ask` 的能力，不管它 `receives` 里订没订。
- 补充进了正在干的那一轮（`interjected`）时，等的是那一轮，`answer` 是那一轮的回答。

### 4.3 急缓（`urgency`）

一个会话同一时间只干一轮。会话闲着时，除了 `note`，都是马上开始一轮（`started`）。正在干的时候：

| 取值 | 名字 | 怎么处理 | `disposition` |
|---|---|---|---|
| `interrupt` | 打断 | 停下手上这一轮（停下前做了的留在历史里），马上带着新内容重来；排着的不受影响 | `interrupted` |
| `interject` | 补充 | 在下一个步骤之间（工具跑完、下一段请求之前）塞进这一轮；这一轮没有下一步了（直接答完）就紧接着为它再干一轮 | `interjected` |
| `queue` | 排队（默认） | 这一轮干完再干，先来先干 | `queued` |
| `note` | 只记下 | 记进会话（模型以后能看到），不回复、不打断；正在干时这一轮存档时记进去 | `noted` |

典型用法：语音里用户插话 → `interrupt`；用户说「顺便……」、聊天里追发一条 → `interject`；
新来一封邮件、定时任务 → `queue`；传感器读数、背景信息 → `note`。

权限（[§8.1](#81-权限permissions)）：一轮能用哪些工具看**交来这句话的连接**的 `tools`。所以补充只有和正在干的这一轮权限一样时才塞进去，
不一样的改成排队（不借别人的工具）；打断要全部工具的权限（`tools: "all"`），不然也改成排队（不许停下别人的活）。

### 4.4 会话（请求）

| 方法 | 参数 | 回话 |
|---|---|---|
| `sessions.list` | `{delta?}` | `[{id, title, cwd, created, updated, working, turn?, waiting?, team?, more?, adding?, queue?}]`，新的在前；在干活的带 `turn: {id, text, kind?, request?}`（哪一轮、交来的原话，后连上来的界面据此接着显示；`kind` 是 `next` 的是它自己接着做的，断在半路接着做的带 `request`：用户原来要的是什么）和 `waiting: [{type, data}]`（停下来等着用户的，没有是空的；还没答的 `approval`、`question` 事件原样，后连上来的据此接着标、接着能答），派出去的子智能体、工作流还没交回的带 `team`（几件；主智能体自己停下了也有）和 `asking`（它们停着等用户批的，样子同 `waiting`，`data.agent` 是哪一个）、`resting`（它们在等额度恢复的 `[{agent, kind, resumeAt}]`，没有是空的；`sessions.retry` 也叫得动它们），连发给别的会话、等着回话的都算上、还没完的带 `more: true`，补充进这一轮、它还没看到的带 `adding: [{turn, text}]`，排着的带 `queue: [{turn, text}]`。给了 `delta: true` 就回 `{sessions, gone}`：和上次给这条连接的比，变了的那几行、没了的那几个 id；第一次是全部。会话多、线路慢时省得每轮都传整份。回的这份和事件不交错：收到它之前说过的（开始了、做完了、`rest`）都在里面，之后说的都是它之后的。在别的会话下面的（会话里开的、`sessions.create` 带 `parent` 的）带 `parent`（上面那段的 id）和 `born`（什么时候开的，毫秒，几段排先后用）；上面那段删掉了的照样带着，当成最外面的列 |
| `sessions.create` | `{cwd?, focus?, id?, instructions?, owner?, parent?, first?}` | 新会话 `{id, title, cwd, created, updated, owner?}`；`cwd` 默认焦点会话的工作目录（没有焦点用大脑的工作目录）；`focus: true` 顺便设成焦点；`id`：用这个 UUID（客户端先定好 id 再建，比如 Friday 的网关），这个 id 已经有了就回那段会话。全权的连接还能给：`instructions`——这段会话专用的系统提示，接在主智能体的后面（子智能体不带；存在会话里；这个 id 已经有了、给的又和存着的不一样时换成新的，下一轮起用它——Friday 助手的人设改了这样跟上）；`owner`——「#」开头的名下（如 `#assistant`），Friday 的会话列表不列（同分出去的另一支 `#branch`）；`parent`——开在哪段会话下面（见下面的 `parent`）。`first`：第一句，参数同 `sense`（不用给 `session`；全权的给了 `engine` 也记成这段用的模型），和建会话一次做完：没交成就连这段也不留，断在哪都不会剩一段空的。回话多一个 `first`：这回交没交（话里贴着密钥的还有 `secrets`，同 `sense`）——断开了拿同一个 `id` 再来一遍，说过了的不会说两遍 |
| `sessions.get` | `{id, from?, before?, limit?, live?}` | 会话全文：上面的字段 + `history`（OpenAI 格式的历史）+ `working`（在干的那一轮的 id 或 `null`）+ `focus`。给了后三个里的任何一个就只回历史的一段，多回 `from`（从第几条开始）、`total`（一共几条）：`before` 之前的最后 `limit` 条，往前凑到一轮的开头（一轮不拆开，所以可能多给）；给了 `from` 就从那条起，不凑。`live: true`：正在干着的话多回 `live: {turn, n, events}`——这一轮到现在的事件（`{type, at, data}`，连着的 `text` / `thinking` 合成一段、`until` 是最后一块到的时候），半路打开的界面照事件的顺序过一遍就补上了；之后来的事件带着 `n`，小于等于这里的 `n` 的已经在里面 |
| `sessions.focus` | `{id}` | `{focus}`：设焦点 |
| `sessions.stop` | `{id?, kids?}` | `{stopping, unsaid?}`：停下正在干的一轮（`kids` 为 true 时连它下面的几段会话一起停；排着的也不干了，派出去的子智能体、工作流也停；它们交回的只记进历史，不再为它们开一轮。它自己已经说完、只剩派出去的在干时也停得了，这时 `stopping` 是 false）；不给 `id` 是焦点会话。`unsaid` 是用户说了、还没轮到的几句（`{会话 id: [原话]}`，补充的在前、排着的在后）：由叫停的界面留着，好接着用 |
| `sessions.remove` | `{id, kids?}` | `{removed, kids}`：删掉一段会话（在干活的、派出去的子 Agent 先停下，都停了再删，最多等 10 秒）：存档、读过的文件、会话改动的基线、子 Agent 的运行记录一起删。`kids` 为 true 时它下面的几段会话也删（置顶了的一段和它下面的除外：在列表里单独放着），回话里的 `kids` 是删了哪几段；不带时下面的留着 |
| `sessions.dequeue` | `{id, turn}` | `{removed}`：拿掉还没轮到的一句（`sense` 回的那一轮；补充的一句用 `sessions.list` 里 `adding` 的 `turn`） |
| `sessions.fork` | `{id, keep?, newID?, hidden?}` | 新会话的摘要：复制一段（`keep`：只要历史的前这么多条），`newID` 用这个 UUID；`hidden: true` 记在 `#branch` 名下（列表里不出现、`-c` 不接它），存放分出去的另一支（Friday 改一条重发、切分支） |
| `sessions.truncate` | `{id, keep}` | 摘要：历史截到前 `keep` 条（重试、改一条重发） |
| `sessions.copy` | `{id, from}` | 摘要：这段的历史换成 `from` 那段的（切分支）。截短、换历史都不动在干活的会话 |
| `sessions.prefs` | `{id, mode?, thinking?, engine?, team?, dirs?, allowed?, parent?}` | 这段会话上选的 `{mode, thinking, engine, team, dirs, allowed}`（没选过的 `thinking`、`engine` 是 null），给了哪几样先改哪几样。`dirs` 是工作目录以外另外加的目录（全路径，最多 20 个，新加的要真有；整份换，空的是都去掉）：下一句起系统提示里告诉它，读里面的不用再批准，`files.find` 也找得到，命令改了里面的也算进 `changes.*`；`sense` 不用带。子会话建好时照上级的抄一份（自己先设过的不动，设成空的也算），以后各管各的；还没建出来的给 `parent`，回的 `dirs` 就是建好以后会有的。`allowed` 是答过「都行」、不再问的：`[{tool, target, under, text}]`，`text` 是给人看的一句；给它是只留这几条（收回别的），原来没有的加不进去。答了「都行」会推 `changed` 的 `prefs`。和 Friday 客户端选的是同一份（`friday.json`）；只是记着，`sense` 时照样要自己带上。`mode` 例外：正在干的一轮（连派出去的子智能体）从下一步起就照新的，别的几样下一轮才换。只给全权的连接（下面几个 `sessions.*`、`models.*`、`files.*` 也是） |
| `sessions.branches` | `{id}` | 改一条重发分出去的几支：`[{at, index, choices}]`——历史第 `at` 条（从 0 数）那里分开，`choices` 按先后是各支的 id，正在用的是第 `index` 个（写成 null）。和 Friday 客户端是同一份 |
| `sessions.branch` | `{id, at}` | 改一条重发之前：整段存成另一支，历史截到第 `at` 条之前；回 `sessions.branches` 的结果。接着 `sense` 发改好的那句（`sense` 带 `at` 是一次做完） |
| `sessions.select` | `{id, branch}` | 切到另一支：正在用的存起来，那支换上来；回 `sessions.branches` 的结果。在干活的会话不能分、不能切 |
| `models.list` | `{details?, look?}` | 能选的模型 `{default, models: [{id, title, model, vision, levels}]}`：`id` 给 `sense` 的 `engine`，`levels` 是能选的思考档位（空的 = 不能选）；不带地址、密钥；`details` 为真时多带 `baseURL`、`key`（有没有密钥）、`secret`（密钥叫什么名字，不是密钥本身）、`fixed`（环境变量定的、能力提供的，这里改不了）、`tune`（细项现在是什么：`vision` auto / yes / no，`known` 能不能看图试过或定了没有，`thinking` auto / none / toggle / effort / thinkingType，`usual` 是 auto 时猜的哪种，`extraBody` 每次请求额外带的 JSON，`contextTokens` 填的上下文上限（0 是没填），`context` 没填时按多少算：服务报的、学来的，不知道是 null，`tier` 算哪一档 auto / fast / balanced / strong，`usualTier` 是 auto 时照名字猜的）、`new`（套餐、Claude Code 新出的，还没看过；`look` 为真是打开了模型菜单：看过了，以后不再标，顺便在后台问各家套餐又出了新的没有，有会报 `changed`）、`summary`（一句说明，Claude Code 的才有）、`older`（其他版本，菜单里收进「更多版本」；不是就不带）、`needsUpdate`（更新 Claude Code 以后还能选的几个叫什么，记在它的头一个模型上；没有就不带）、`auto`（额度用完时能不能自动换到它，按活给子智能体挑时也看它）、`standin`（它的额度用完了，现在由谁顶着：`{id, until}`，没有就不带），外面多一个 `fallback`（额度用完时 `switch` 换一个 / `wait` 等恢复）——设置页用。关掉的、现在没有能力提供的不列 |
| `models.save` | `{id?, title?, baseURL, model, apiKey?, secret?, vision?, thinking?, extraBody?, contextTokens?, tier?}` | `{id}`：加一个（不带 `id`）或改一个模型，下一轮起生效。`vision`、`thinking`、`extraBody`、`contextTokens`、`tier` 是细项，取值同 `models.list` 的 `tune`，没给的不动；`contextTokens` 写数字、`"256K"`、`"1M"` 都行，空的是不填。没给 `apiKey` 就用存着的；`secret` 是密钥在 `secrets.json` 里的名字（和 Friday 同名就共用一把，不给按主机起），值只进密钥库、从不回出来。`edith` 是 `config.json` 顶层那个 |
| `models.remove` / `models.default` | `{id}` | 删一个（密钥留着）/ 新对话默认用它 |
| `models.service` | `{from?: {baseURL, secret}, baseURL, apiKey?, secret?, models: [名字]}` | `{}`：一家服务（接口地址、密钥名都一样的几个模型）一起存。不带 `from` 是新接一家（同名的密钥已经有、值不一样时另起名字）；带着就是改那一家：`models` 里没有的去掉、多出来的加上（照这家的另一个配），地址、密钥换了几个一起换；`models` 空着是不要这家了，没别处用的密钥也删掉。默认的模型没了就换成头一个用得上的 |
| `models.switch` | `{baseURL, secret, on}` | `{}`：整家关掉、打开。关掉的不列、哪儿都不用，配置和密钥都留着（`engines` 里的 `disabled`，和 Friday 是同一份），默认的在里面时先用别的、再打开还是它；`models.list` 带 `details` 时另外列在 `off`：`[{baseURL, secret, key, models: [名字], at}]`（`at`：排在第几家，开着的一起数） |
| `models.fallback` | `{mode?, id?, auto?}` | 额度用完时：`mode` 是 `switch`（换一个能用的接着做，默认）或 `wait`（等它恢复）；`id` + `auto` 定能不能自动换到那个模型。记在 `config.json` 的 `quotaFallback`、`disallowedSubAgentEngines`，和 Friday 是同一份 |
| `models.agents` | `{id}` | 派出去的子智能体用哪个模型：空的 = 和对话一样（默认）、`auto` = 按活挑（查看用快的、动手用均衡的、难题用强的，主智能体也能点名）、其余是固定那个的 `id`。`models.list` 带 `details` 时在 `agents` 里。记在 `config.json` 的 `subAgentEngineID`，和 Friday 是同一份。想多深不看这个：一律按派活时说的 `work` / `thinking` 定，不超过这段对话选的 |
| `sessions.retry` | `{id, agent?, engine?}` | 这段会话在等额度恢复、等网、等服务缓过来：现在就再试一次（它自己的、派出去的一起）；给了 `agent`（子 Agent 的 id）只叫那一个。给了 `engine`（模型 id）就换成它接着做，用哪个不记在会话上的（助手）用这个；就是正在等的那个的话接着等。`{retrying}`，没在等的是 false。旧的大脑不认 `agent`、`engine`，照原来的一起再试 |
| `modes.default` | `{mode?, autoContinue?}` | `{mode, autoContinue}`。`autoContinue`（`config.json` 的同名那项，默认关）：一轮做完、模型说了还能接着做哪一块的，不等用户点，自己接着开一轮；大脑中途没了、断在半路的，起来后也自己接着做（来源的 `kind` 都是 `next`；用户没再说话最多连着 5 轮，到了就停下等点；`apart` 的、计划模式里的不自己做）。`mode`：会话上没选过权限的按哪个（`auto` / `plan` / `full`），给了就先改。和 Friday 设置里的「默认权限」是同一份（`config.json` 的 `defaultPermissionMode`） |
| `prompt.own` | `{text?}` | `{text}`：用户自己写的那段系统提示，每段对话都带上、接在 EDITH 自己的后面；给了就先改，空的是不要了。和 Friday 设置里的「系统提示词」是同一份（`config.json` 的 `systemPrompt`） |
| `prompt.stops` | `{key?, on?}` | `{items: [{key, title, on}]}`：哪些事停下来交给用户（`money`、`account`、`secret`、`authorization`、`decision`、`handsOn`、`system`），加一样 `paid`（用按量计费的能力前先问）；给了 `key` 就先改成 `on`。和 Friday 设置里的是同一份（`config.json` 的 `userStopsOff`、`confirmPaidCalls`） |
| `models.offered` | `{baseURL, apiKey?, secret?}` | `{models: [名字]}`：这个接口自己报的（`GET /models`）。没给密钥就用 `secret` 那把，再没有用接口地址相同的那个存着的；向量、生图、语音这些不能对话的不列 |
| `sessions.search` | `{query}` | 找内容里有这几个词（空格分开、都要出现、不分大小写）的会话，新的在前，最多 50 段：`[{id, text}]`，`text` 是最后一处的前后一段。只找用户的话和回答 |
| `sessions.elsewhere` | 无 | `[{dir, sessions: [{id, title, cwd, created, updated, parent, pinned, asks, rests}]}]`：这台机器上别的目录里的会话（最近用过的目录在前）。`asks` 是它停在那儿等用户（那边的大脑没开着也算）：`approval` 等批准、`question` 等回答；`rests` 是停在那儿等额度恢复、几点再试；不在等就不带。只能看；要打开就接到那个目录的大脑上。目录没了的不列 |
| `sessions.pin` | `{id, pinned?}` | 置顶、不置顶（记在 `friday.json`，和 Friday 同一份）；`sessions.list` 里置顶的带 `pinned: true` |
| `sessions.touch` | `{id, what?}` | 没经过 EDITH 改了会话（直接写了 `friday.json`、存档）的来说一声，别的连接收到 `changed`；`what` 是 `list`（缺省）/ `prefs` / `history`。改了模型表（`config.json`）写 `{what: "models"}`，不带 `id` |
| `sessions.rename` | `{id, title}` | 改会话名字，回 `{title}`；在干活时也能改 |
| `files.put` | `{id, name, offset?, data}` | `{path}`：传一个文件到大脑这台（`~/.edith/uploads/<id>/<name>`），`data` 是 base64，一块最多 1 MB，大的按 `offset` 接着传；前面的不在了报「…要从头传」。传好的路径给 `sense` 的 `images`，或写在话里 |
| `files.get` | `{path, offset?, limit?}` | `{size, modified, data}`：读大脑这台的一个文件，`modified` 是什么时候改的（毫秒；断了接着要时看它变没变），`data` 是 base64，一块最多 1 MB，给了 `limit` 就最多给这么多字节：线路慢时要小一点，别的消息少等（界面显示对话里的图用） |
| `files.list` | `{path}` | `{path, items: [{name, dir, size, modified}], more}`：大脑这台的一个目录里有什么（只这一层，藏着的也列），目录在前；`modified` 是什么时候改的（毫秒）；最多 2000 个，`more` 是没列的有几个 |
| `space.list` | — | `{path, free?, items: [{id, bytes, spare}]}`：EDITH 的数据目录里各样东西占多少、能清掉多少。id：`talks`（对话和它们的改动记录）、`uploads`（传上来的图和附件）、`logs`、`trash`（删掉的技能、子智能体）、`powers`（本地能力、下载的工具）、`rest`；`free` 是那个盘还剩多少（Windows 不报） |
| `space.clear` | `{id}` | `{freed}`：清掉没用的。只有 `uploads`（7 天前传的、对话和设置里都没提到的）、`logs`（7 天没再写的）、`trash`（全部）能清 |
| `tools.switch` | `{name, on}` / `{names, on}` | 关掉 / 打开一个、几个工具（`config.json` 的 `disabledTools`，和 Friday 的 设置 › 工具 同一份），下一轮起生效。只给全权的连接（下面到 `memory.*` 都是） |
| `mcp.add` | `{name?, what}` | `{names}`：加 MCP 服务，记进全局的 `mcp.json`。`what` 认三种：启动它的命令（前面可以带 `KEY=值`）、网址、粘贴的 JSON（整段 `mcpServers` 或其中一项）。没给名字就照包名、网址起。不在这里连 |
| `mcp.edit` | `{old, name?, what}` | `{names}`：改一个，`what` 同上、只能写一个；整段换掉写着它的那层里的（项目的就改 `.mcp.json`），开关照旧。`name` 不一样是改名 |
| `mcp.switch` / `mcp.remove` | `{name, on}` / `{name}` | 关掉 / 打开、删掉：改写着它的那层；项目的 `.mcp.json` 的开关记在本地那层 |
| `mcp.trust` | `{name, on}` | 信任它（`autoApprove`）：它的工具不再一次次问。记在哪同开关，不用重连；`tools.list` 的 `mcp.trusts` 是有这个方法 |
| `mcp.check` | `{name}` | `{tools: 个数}`：连上看看，连不上报原因；要登录的报「要登录」 |
| `mcp.login` | `{name, redirect}` | `{url}`：开始登录（OAuth 2.1 + PKCE）。界面在自己那台打开 `url`，在 `redirect`（只许 `http://127.0.0.1:端口/…`）上等浏览器跳回来 |
| `mcp.login.finish` | `{state, code}` | `{names}`：拿跳回来的两样换令牌，回能用上的服务。令牌记在 `~/.edith/mcp-auth.json`，快到期、被拒时大脑自己续 |
| `memory.list` | `{query?, archived?}` | `{items, total, archived}`：记忆库里在用的（`archived: true` 是归档了的），新的在前，最多 200 条；query 的每个词都要有。用户定的规矩（[EDITH.md](EDITH.md) 记忆库一节）多一个 `rule: true`。回的 `archived` 是一共归档了几条 |
| `defs.list` / `defs.get` | `{}` / `{kind, name}` | 现成的子智能体和命令：`{agents, commands}`，每个 `{name, description, source, file, fixed}`（fixed：插件带的，只能看）；get 另有 `tools`、`hint`、`body` |
| `defs.save` / `defs.remove` | `{kind, old?, name, description?, tools?, hint?, body}` / `{kind, name}` | kind 是 `agent`、`command` 或 `skill`（技能列在 `tools.list` 里；一个文件夹一个，改的是 SKILL.md，只动 `~/.edith/skills` 里自己的，插件、Claude Code、Friday 带的不让动，删是挪走整个文件夹）；没给 `old` 是新加（放在 `~/.edith` 下）。只改给了的几项，头里别的原样留着；删掉是挪进 `~/.edith/trash` |
| `secrets.list` | `{}` | `{secrets: [{name, users, from?, at?}]}`：密钥库里有哪些，值从不回出来；`users` 是谁在用（按名字引用它的模型、能力提供方，配置里写着它的 MCP 服务）；自动收进来的带 `from`（从哪来）、`at`（Unix 毫秒） |
| `secrets.set` / `secrets.remove` | `{name, value}` / `{name}` | 存一个（同名的换掉；名字用大写字母、数字、下划线）、删一个 |
| `secrets.release` | `{name}` | 自动收错了、不是密钥：移出去，以后不再收这个值；对话里已经写成名字的照样换得回去 |
| `secrets.scan` | `{}` | 旧对话里明文写着的密钥（所有目录的会话和子 Agent 的记录）：`{found: [{id, name, shown, around, sure, known, talks, title}]}`。`shown` 只露前后三个字，`around` 是那处前后几个字；`sure` 是格式、上下文都像密钥，其余的（「名字=值」）容易认错；`known` 是密钥库里已经有的；`talks` 在几段对话里。只看不动 |
| `secrets.sweep` | `{ids}` | 挑了的收进密钥库、对话里换成名字：`{secrets, talks, busy, failed}`，新收了几个、改了几段；`busy` 是正在用、没动的有几段（过会儿再来一次） |
| `memory.add` / `memory.set` / `memory.remove` | `{text}` / `{id, text?, pinned?, archived?}` / `{id}` | 记一条、改字 / 设常驻 / 归档和恢复、删掉 |
| `import.list` | `{quiet?}` | 这台上 Friday、Claude Code、Codex、Xcode、Hermes 里有、这里还没有的：`{items: [{id, from, kind, name, text, project, file}]}`，kind 是 `memory` / `mcp` / `skill`；Friday 的还有 `session`（对话）、`model`、`service`（在线服务）、`secret`（单独的密钥）、`plugin`、`key`（这里有、密钥不一样的：挑了就换成它的，`quiet` 时不列）、`setting`（归大脑管的设置，它改过、和这里不一样的；这里也改过的带 `careful: true`，界面先不勾，`quiet` 时不列）。只看不动；MCP 服务的环境变量、请求头不给出来。`quiet` 为真是自己找的那次（不是人点的）：Mac 上不碰桌面、文稿、下载、iCloud 里的，免得弹出系统的权限询问。还带 `friday: {data, assistant, prefs}`（没装 Friday 是 null）：它的数据、助手各在哪个目录，不归大脑管的设置（配色、助手说话、内置钩子这些，键名照它的）——定时任务、助手、聊天工具、脚本工具、钩子、声纹归 edith-friday 管，客户端拿这一整份去问它的 `bring.list` / `bring.take` |
| `import.take` | `{ids}` | 拷进来（原来的不动，同名的不盖）：`{memory, mcp, skill, failed}`，前三个是各拷了几个，Friday 的那几类也各有一个数。对话照原来的目录、编号、时间放，再搬一次只接上后来又聊的（src/friday.rs）。MCP 服务不在这里连。把配置带到另一台机器不走协议：`edith --pack \| ssh 主机 edith --unpack`（src/pack.rs；两边密钥不一样的要点名才换；插件整个文件夹带过去，它的 MCP 服务等那台的 edith-friday 接上） |
| `workspace.branch` | `{}` | `{branch}`：工作目录现在在 git 的哪个分支；没在分支上的是提交号前七位，不是仓库的是 null。问过以后每两秒看一眼，换了推 `changed`（`what` 是 `branch`）。只给全权的连接 |
| `files.find` | `{query, session?}` | 按名字找工作目录里的文件、文件夹（界面上打「@」用）：最多 50 个相对路径，文件夹末尾带 `/`。给了 `session`，它另外加的目录（`sessions.prefs` 的 `dirs`）里的也找，给全路径。隐藏的、依赖、构建目录不进去。只给全权的连接 |
| `commands.list` | 无 | 界面上打「/」能用的：`[{name, description, hint, source, kind}]`，`kind` 是 `command`（`.edith/commands`、`.claude/commands`、`~/.claude/commands`、`~/.edith/commands` 这些目录里的 .md，和装着的插件带的，名字是「插件:命令」，光写命令名、只有一个对得上时也认）或 `skill`。`sense` 带上 `commands: true`，话是「/名字 参数」时大脑展开成它的内容交给模型（正在干时排到这一轮后面），存档里用户那条的 `x_edith_typed` 记着原来打的；文件头的 `model`、`allowed-tools` 这一轮照着用，正文里的 !`命令` 先跑好、换成输出。只给全权的连接 |
| `agents.list` | `{session?, last?}` | `[Agent]`：这个进程里的子 Agent（在跑的、跑过的），带运行记录 `transcript`；给了 `session` 只要那段会话的，以前的进程跑过的（存着的运行记录）也给，那时没做完的 `state` 算 `failed`；给了 `last` 的话做完的只要最近这么多个（没做完的都给）。Agent 见 §7 的 `agent` 事件；这份和 `agent`、`agent.event` 不交错：收到它之前说过的都在里面，之后说的都是它之后的，收到就整个换掉 |
| `agents.stop` | `{id}` | `{name}`：停掉一个子 Agent（它往下派的跟着停；同 stop_agent）。工作流里还没轮到的那步也停得了，马上算停了，靠它的后面几步跳过 |
| `agents.send` | `{id, text}` | `{name, item}`：给在做的子 Agent 追加指示（同 message_agent，它做完当前这一步就看到，正写着最后那段的写完再看、重写一遍）；已经交回、正要交回的出错；`item` 是这一条的 id |
| `agents.dequeue` | `{id, item}` | `{removed}`：拿掉它还没看的那条追加指示（Agent 的 `inbox` 里列着） |
| `changes.list` | `{session}` | `{files:[{path, status, known, text, added, removed}]}`：这段会话（含它派的子 Agent）改了哪些文件——净改动，`status` 是 A / M / D，不知道原文的 `known: false`、增删是 -1 |
| `changes.diff` | `{session, path}` | `{path, status, known, binary, tooLarge, old?, new?}`：一个文件的改动（基线和现在的全文，各最多 1 MB）；这段会话没动过它回 `-32002` |
| `changes.revert` | `{session, path?}` | `{failed:[{path, error}]}`：撤销——改回这段会话第一次动它之前的样子，新建的删掉；不给 `path` 撤全部；撤不了的（不知道原文）列在 `failed` 里 |

| `tools.list` | 无 | `{tools:[{name, description, group, readOnly, parameters?}], disabled, skills:[{name, description, file, source}], skillsDirectory, mcp:{servers, unknown, global}}`：设置页看的——自带的、记忆、派子 Agent 的、能力的动作、连过的 MCP 服务的工具（`group` 是 `builtin` / `agents` / `capability` / `mcp:<服务>`），`config.json` 里关掉的、技能、合起来的 MCP 配置 |

Friday 的内置终端、浏览器、智能体的浏览器工具不在大脑里：在 edith-friday 常驻的那份（整台机器一个，像 edith-connect；
[edith.tools/docs/FRIDAY.md](https://github.com/integemjack/edith.tools/blob/main/docs/FRIDAY.md)），浏览器工具是它的动作（`friday__browser_navigate`……）。

会话改动的基线（同 Friday 的 SessionChanges，存的格式一样）在 `<项目数据目录>/changes/<会话>/`：write_file / edit_file 写之前记原文；
run_shell 执行前后各看一遍工作目录和命令里写到的路径，新建的记「原来没有」，改的、删的拿执行前每行的指纹到 git 里找 HEAD / 暂存区对得上的那一版，
没提交的和命令里点名的开跑前先留一份（一次最多 16 MB），都没有的只知道改过（撤不了）。超过 1 MB 的不存原文，一段会话最多 1000 个文件。

### 4.5 `act.progress`：动作的进度（通知）

```json
{"jsonrpc": "2.0", "method": "act.progress", "params": {"call": "c12", "text": "下载中", "fraction": 0.4}}
```

`call` 是 `act` 里给的那个。EDITH 把它变成那一轮的 `notice` 事件（「能力「x」：下载中（40%）」）。

### 4.6 `log`（通知）、`ping`（请求）

- `log {level?, text}`：记进这个能力的日志（和写标准错误一样）。
- `ping`：回 `{}`。两边都可以发，用来探活。

### 4.7 `capability.update`（通知）

握手以后动作变了（Friday 的脚本工具加了、改了、开关了）：发一份新的 `actions`（格式同 `initialize` 回话里的），EDITH 整份换掉，
下一段请求就按新的给模型。

```json
{"jsonrpc": "2.0", "method": "capability.update", "params": {"actions": [{"name": "get_weather", "description": "…", "parameters": {…}}]}}
```

## 5. 会话与焦点

- **按目录工作**：一个大脑管一个目录（工作目录），会话存在 `~/.edith/projects/<工作目录的路径，不是字母数字的换成 ->-<路径哈希>/sessions/<id>.jsonl`（只追加，一行一条）
  （不放进项目目录：同一个目录开几个大脑各写各的文件，worktree 删了对话也不丢）。工具的相对路径按会话的工作目录算。
- **客人只用自己名下的会话**：权限不全的连接（中转的远程设备、`permissions` 收窄过的能力，[§8.1](#81-权限permissions)）是客人。
  它交来的话进**它自己名下**的会话（会话的 `owner` 是它的名字；没指明会话、`focus` 都是它名下最近的一个，没有就新开），
  `sessions.list` / `sessions.get` 只看得到自己名下的，事件也只收自己会话的，不能换焦点、不能停下别人的会话。
  不然它的话进了主人的会话历史，之后全权的那一轮照样看得到（借权注入），它也能看主人的全部对话。
- **焦点会话**：没指明会话的话交给它。`edith "…"` / `edith` / `edith run` 时是这次新开的会话；`-c` 接着这个目录最近的会话，
  `-r <id>` 接着指定的。能力可以用 `sessions.focus` 换焦点。

## 6. EDITH → 能力

### 6.1 `act`：做一个动作（请求）

模型调了 `<能力名>__<动作名>` 这个工具时：

```json
{"jsonrpc": "2.0", "id": 12, "method": "act", "params": {
  "call": "c12", "action": "listen", "arguments": {"on": true}, "session": "5d0c…", "turn": "a1b2c3d4e5f6", "agent": null
}}
```

回话：

```json
{"text": "开始听了", "ok": true, "media": [{"path": "/tmp/shot.png", "mime": "image/png"}]}
```

- `agent`：子 Agent 调的是它的 id，主智能体调的是 `null`（能力可以只给主智能体做的动作，比如建定时任务）。

回话里：

- `text`：给模型看的结果（不是字符串的会转成 JSON 文字；太长的留头尾截掉）。
- `ok`：默认 `true`；`false` 表示没做成（模型会看到失败）。
- `media`：产出的文件（`path` 或 `url`），列在结果后面。
- 回 JSON-RPC 错误也算没做成，`error.message` 交给模型；`-32005`（设备忙）时 EDITH 说清被哪个目录的大脑占着。
- 超过 `timeoutSeconds`（默认 600）没回话：算失败。
- 做动作时可以随时发 `act.progress`。

### 6.2 `act.cancel`（通知）

```json
{"jsonrpc": "2.0", "method": "act.cancel", "params": {"call": "c12"}}
```

这一轮被停下了，EDITH 不再等这个动作。能力应该尽快停手；之后再回的话 EDITH 不理。

### 6.3 `event`（通知）

见 [§7](#7-事件event)。只推 `receives` 里订了的类型（以及它自己 `ask` 的那几轮的全部事件）。

### 6.4 `shutdown`（通知）

EDITH 要它退出（[§3.3](#33-结束)）。

### 6.5 `approve`（请求）

模型要做要批准的事（改文件、跑命令、打开新网站、读工作目录外或敏感的文件、访问本机 / 内网、没说自己只读的动作和 MCP 工具）时，
EDITH 问能批准的人：这一轮是这个能力交来的、它声明了 `approves`、又是全权的，问它；不然问终端或别的能批准的全权能力。

```json
{"jsonrpc": "2.0", "id": 30, "method": "approve", "params": {
  "session": "…", "turn": "…", "tool": "run_shell", "target": "rm -rf build", "summary": "跑命令：rm -rf build（在 /w）",
  "arguments": {"command": "rm -rf build"}, "origin": "phone", "call": "call_8f2…",
  "always": "跑命令：rm -rf build"
}}
```

`call` 是哪一个工具调用（同 `tool` 事件的 `id`）：界面按它把「允许 / 拒绝」放在那张工具卡片上。子 Agent 要做的还带 `agent`（它的 id）：
那张卡片在它的运行记录里（`agent.event` 的 `tool`），不在主会话这一轮。藏起来的会话（`owner` 以 `#` 开头，如助手自己的 `#assistant`；普通会话是空的）
由它的主人去问用户、经 `approvals.resolve` 答，只列普通会话的界面不用摆出来，也不用回话。

能批准的全权连接有几个（几个 Friday 客户端开着）就都问，等着的时候才连上来的也问，谁先答算谁的；其余的收一条 `approve.cancel`（通知 `{session, call, agent}`），把待确认收掉。

回话：`{"decision": "allow" | "always" | "deny", "reason"?: "…"}`。`always`：这个会话里同类的都行，放开的是什么就是请求里的 `always` 那句（命令是这一条，网页是这个网站，写和改是这个项目里的文件），
同一段会话里等着的同类也一起放行（它们各收一条 `approve.cancel`；等着时在 `sessions.prefs` 改选了权限、照新的不用问的也是这样），以后在 `sessions.prefs` 的 `allowed` 里看得到、收得回；`deny` 的 `reason` 交给模型。
不限时，人走开多久回来都还能点；这一轮被停下就不等了。没人能批的就不做——`edith run`（一直开着的大脑）例外：等能批准的连上来再问它，
问着的那个断了也接着等下一个，Friday 客户端关了再打开、换一台设备连上来照样能批。命令行接上来跑的（`edith attach "…"`，多半是脚本在等它退出）
没有能批准的界面连着时只等 10 分钟，开始等时推一条 `notice`。子智能体的时限（`deadline_seconds`）等批准时不走。
等着时用户没点、另外说了话（`sense` 的「补充」或「打断」，`kind` 是 `user` / `speech` / `message`）：收掉卡片、这件先不做，那句马上塞进这一轮（打断的停下这一轮、带着它重来），模型看完还要做的会再问；
子智能体要做的不受影响（那句是跟主智能体说的）。
`--auto`、`~/.edith/config.json` 的 `permissions` 见 [EDITH.md](EDITH.md#信任与审批)。

#### `approvals.resolve`（能力发来的请求）

全权的连接替用户答一件正在等批准的（2026-11-25；edith-friday 的助手用：设置里允许它自己批、或用户在聊天工具里点了「批准 / 拒绝」）：

```json
{"jsonrpc": "2.0", "id": 9, "method": "approvals.resolve", "params": {
  "session": "…", "call": "call_8f2…", "agent": null, "decision": "allow", "reason": "…"
}}
```

`session`、`call`、`agent` 对上 `approval` 事件里那一件（`agent` 主智能体的不写或 null）；`decision` 是 `allow` / `always` / `deny`
（`reason` 只在 `deny` 时交给模型）。回话 `{"resolved": true}`：答上了，正问着的能力收 `approve.cancel`；`false`：没在等（答过了、没这件、
客人的会话——客人的只能它自己批）。客人连接发来回 `NOT_PERMITTED`。

### 6.5.1 `question`（请求）

模型拿不准、用 `ask_user` 问用户时，EDITH 问全部声明了 `asks` 的全权连接（等着的时候才连上来的也问），谁先答算谁的，其余的收一条 `question.cancel`（通知 `{session, call}`）：

```json
{"jsonrpc": "2.0", "id": 31, "method": "question", "params": {
  "session": "…", "turn": "…", "call": "call_8f2…",
  "questions": [{"question": "登录页改成哪种样式？", "multiple": false, "recommended": 0,
                 "options": [{"label": "卡片式", "detail": "和现在的首页一致"}, {"label": "列表式", "detail": ""}]}]
}}
```

1–3 题，每题 2–4 个选项；`recommended` 从 0 起，没有是 `null`。回话 `{"answers": ["卡片式"], "reply"?: "…"}`：`answers` 每题一条（选项名，
多选用「、」连起来；用户自己写的原样；空 = 没选），全空是跳过；`reply` 是没点选项、直接回的一句，有它时不看 `answers`。

这一轮停在这里等，不限时；停下这一轮就不等了；答题的界面断了、大脑重启了，等下一个连上来再问（编号不变）。等着时用户另外说了话（`sense` 的「补充」；子智能体、别的会话交回来的不算）就收掉题，按那句接着做。
没有能答题的界面交来的话，模型拿不到这个工具（Friday 的网关 2026-12-23 起也声明 `asks`、`secrets`）。

#### `questions.answer`（能力发来的请求）

在别处替用户答（edith-friday 的助手用：题推到了助手页、聊天工具里）：`{session, call, answers, reply?}`，`session`、`call` 对上 `question` 事件里那一次，
后两个同上面的回话。回 `{"resolved": true}`：答上了，问着的界面收 `question.cancel`；`false`：没在问（答过了、停了）。只有全权的连接能用。

### 6.5.2 `secret`（请求）

模型缺一个密钥、用 `request_secret` 要时，EDITH 问全部声明了 `secrets` 的全权连接，规矩和 `question` 一样（谁先答算谁的，其余的收 `secret.cancel`）：

```json
{"jsonrpc": "2.0", "id": 32, "method": "secret", "params": {
  "session": "…", "turn": "…", "call": "call_8f2…", "name": "GITHUB_TOKEN", "reason": "查私有仓库的问题列表用；在 github.com 的设置里建一个"}}
```

界面把输入遮住，回话 `{"value": "…"}`，空的 = 不给。值直接进密钥库（`secrets.json`），模型只知道存好了；库里已有的不问，等着时别处给了（另一段会话、`secrets.set`）就不等了。
用户话里贴着的（`sense` / `ask` 的 `text`）、工具结果里出现的，认出来也收进库、换成名字（规则在 friday-core 的 `secret_guard`，同 Friday）；`sense` 收了新的，回话多带
`secrets: [名字]`。模型写 `${secret:名字}`：跑工具的那一刻换成值，结果里库里有的值（8 个字以上的）换回名字；派给子智能体的话、`create_*` 建的脚本里留着名字。

### 6.6 `model.endpoint`（请求）

模型的 `baseURL` 不是 `http(s)://`、又有全权的能力在 `models` 里报了它的前缀（Friday 的本地模型 `power://llm`）：每段请求前问一次，

```json
{"jsonrpc": "2.0", "id": 31, "method": "model.endpoint", "params": {"baseURL": "power://llm", "model": "Qwen/Qwen3-8B-GGUF:Q4_K_M", "session": "…", "agent": null, "cwd": "/home/me/proj", "mode": "auto"}}
```

`agent` 是子 Agent 要的（它的 id；主智能体的是 `null`）；`cwd` 是工作目录，`mode` 是这一轮的权限模式（`auto` / `plan` / `full`，客户端没选是 `null`）。回 `{baseURL, apiKey?, body?}`：真地址（OpenAI 兼容，EDITH 往 `<baseURL>/chat/completions` 发）、密钥（不给用配置里的）、要并进请求体的字段
（Friday 本地模型的 `x_friday`）。能力可以先拉起模型服务再回，最多等 3 分钟；回错误这一轮就失败，`error.message` 给用户看。

`power://claudecode`（Friday 的 Claude Code 能力，Friday.Powers 的 [claudecode-protocol.md](https://github.com/integemjack/Friday.Powers/blob/main/docs/claudecode-protocol.md)；2026-11-14 去掉了 OpenCode）：活交给那边自己的智能体（它自己的提示词和工具），
EDITH 不发自己的工具、截断了不追「接着写」、不做交付追问、不跑一轮结束的 `Stop` 钩子（追的话会被当成用户说的下一句）；它跑的工具发成 `external` 事件。

### 6.7 `hook`（请求）

同 Claude Code 的钩子（[Friday 的 HOOKS.md](https://github.com/integemjack/Friday/blob/main/qt/docs/HOOKS.md)）：在 `hooks` 里报了这个时机的全权能力一个个问，
`params` 同 Claude Code 交给钩子命令的标准输入：

| 时机 | 什么时候 | params（都带 `hook_event_name`、`session_id`、`turn`（哪一轮）、`cwd`；派出去的子智能体用工具时还有 `agent_id`） |
|---|---|---|
| `PreToolUse` | 用工具之前（批准之前） | `tool_name`、`tool_input`、`permission_mode`（Friday 选的：`full` / `auto` / `plan` / `default`） |
| `PostToolUse` | 工具跑完 | 同上，加 `tool_response: {success, output}` |
| `UserPromptSubmit` | 交来的话交给模型之前（子 Agent 的不算） | `prompt`：原话；`memories`：系统提示里已经带着的记忆的编号（常驻的、用户定的规矩），要附记忆的不用再附这几条 |
| `Stop` | 一轮做完（没出错、没被停下） | `stop_hook_active`（已经因为它接着做过）、`last_assistant_message` |

回话（都可以不写）：

- `permissionDecision: "deny" | "ask" | "allow"`、`permissionDecisionReason`（PreToolUse）：拦下（原因交给模型）/ 一定问用户（原因写进待确认）/ 免确认（`permissions.deny` 照样拦）。
- `decision: "block"`、`reason`：PreToolUse、UserPromptSubmit 拦下（这条话不交给模型、这一轮报错）；PostToolUse 把原因接在工具结果后面；
  Stop 不让停——原因当一条用户消息接着做，一轮最多 3 次。有一个能力拦下就不再问后面的。
- `updatedInput`（PreToolUse）：换掉参数。
- `additionalContext`：PreToolUse 以外的接在工具结果 / 用户这段话后面交给模型。
- `need`（PreToolUse，EDITH 加的）：能力替**自己的动作**说要不要批准、怎么问——`false` 不用批准；
  `{target, summary, rule, privateNetwork?, sensitive?, stop?}`：问用户时显示 `summary`，答「都行」记 `rule`（如 `friday__browser_navigate(example.com)`，按网站记），
  `privateNetwork` 是访问本机 / 内网（`full` 以外都问，客人的一轮不许），`sensitive` 什么权限模式都问，`stop` 自动模式下也问（点付款、往密码框输入）。

钩子最多等 11 分钟；没回上的当没意见。

## 7. 事件（`event`）

```json
{"jsonrpc": "2.0", "method": "event", "params": {
  "session": "5d0c…", "turn": "a1b2c3d4e5f6", "type": "text", "data": {"text": "好的，"}
}}
```

一轮从 `turn.started` 开始、到 `done` 结束，中间的按发生的顺序：

| `type` | `data` | 什么时候 |
|---|---|---|
| `turn.started` | `{text, origin: {capability, kind, from, turns?}, request?}` | 开始一轮：交来的原话、从哪来（`capability` 为空是终端里打的；`kind` 是 `agent` 的是派出去的交回了，`turns` 是哪几轮派的）；大脑断在半路、起来后自己接着做的带 `request`（用户原来要的是什么） |
| `input` | `{text, origin}` | 干活时补充的话塞进了这一轮（工具跑完、下一段请求之前；原话，同 `turn.started`） |
| `text` | `{text}` | 回答的文字，一块块到（拼起来是这一段回答） |
| `thinking` | `{text}` | 模型的思考（模型给了才有） |
| `tool` | `{id, name, arguments}` | 开始用一个工具（自带的、能力的动作、MCP 服务的） |
| `result` | `{id, name, ok, text, lines?, media?}` | 用完；改文件、跑命令改了文件的带 `lines: {added, removed}`（增删了几行，界面卡片上的「+N −M」）。这一步读到、写出来图片、声音、视频的带 `media`：在那台机器上的路径，最多 9 个（`read_file` 读的、命令新建改过的、能力结果里 `media` 给的；网页操作的截图不算），界面接在这一步下面放出来 |
| `stats` | `{promptTokens, generatedTokens, cachedTokens, promptTime, generateTime, contextParts, contextLimit, contextCompactAt, turn}` | 每段请求的用量（时间是秒；`turn` 是这一轮到现在各段加起来的：`{model, requests, promptTokens, generatedTokens, cachedTokens, promptTime, generateTime, waits}`，`waits` = `promptTime` 是几段加起来的；`contextParts` 是上下文各部分的 token：system / tools / user / replies / toolUse）。一轮里最后一次的记在存档那条回答的 `x_edith_stats` 上 |
| `usage` | `{observedKey, observed}` | 一段请求成功 / 额度用完了（同 Friday 的「顺手记」）：成功时间、响应头里的限流余量、额度用完的时间和恢复时间记在 `~/.edith/service-usage.json`（键 `observedKey` = 接口地址小写去掉末尾 `/` + `\|` + 密钥名）；`observed` 为真 = 额度刚用完、或用完后头一次成功。额度用完时这一轮不失败：能换就换一个模型接着做（见 [EDITH.md](EDITH.md) 的「额度用完」），推一条 `notice` 说换成了谁；换不了、设成等的就等它恢复（服务说了几点就到点后 30 秒，没说按 10、20、30 分钟、之后每小时试，余额不足每 30 分钟），到点接着做，等的时候推一条带 `quota` 的 `notice`；停下就不等了 |
| `notice` | `{text, call?, agent?, quota?}` | 顺带说一句：重试、压了上下文、收到补充、动作进度（带 `call`）、在等额度恢复、等网、等服务缓过来（带 `quota`：`{kind, resumeAt}`，`kind` 是 `usage` 额度用完 / `balance` 余额不足 / `network` 用成过的服务连不上了 / `busy` 答过话的模型一直说自己忙——后两种没有「几点」，好了就接着做，`resumeAt` 是几时开始等的；后面再来别的事件就是不等了）、交付检查追了提醒、子智能体开始 / 交回 / 被打回（带 `agent`：子智能体的 id） |
| `external` | `{id, name, input, status, output?}` | 别处执行的工具的活动，只显示（Friday 的 Claude Code 能力：Claude Code 自己的智能体跑的工具，模型流里 chunk 顶层的 `x_friday.tool`）：同一个 `id` 先 `running`，再 `success` / `failed` / `waiting`（等用户确认：用户下一句回「允许」就放行）。这一轮的都记在回答那条消息的 `x_edith_tools`（`[{id, name, input, status, output, offset}]`，`offset` = 它出现时这一轮已写了几个字） |
| `approval` | `{call, tool, summary, agent?, waiting, approved?}` | 要批准一件事：`waiting: true` 开始等（问能批准的能力、终端），`false` 答了或没人答（`approved` 批没批；没人答不带；用户没点、另外说了话的带 `instead: true`）。看状态的（Friday 助手的状态板）用它标「等确认」 |
| `question` | `{call, waiting, questions?, answer?, secret?, reason?}` | 停下来问用户：`waiting: true` 开始等（`questions` 同 §6.5.1；要密钥的是 `secret`、`reason`），`false` 答了或不等了（`answer`：「已选：卡片式」「跳过了」「另外说了话」这样的一句） |
| `done` | `{answer, stopped, error, fault?, start?, more?, next?, apart?}` | 这一轮结束。`fault`：出错的是问模型那一下的，问的是谁、服务回了什么：`{model, url, status?, body?}`（`body` 是原样的正文，最多 4000 字；没连上的没有后两样）。`next`：模型说还能接着做的一块（`offer_next`）；`apart: true`：跟这段会话无关，该另开一段做；和 `more: true` 一起出现的，是开着「自动继续」、已经自己接着做了。`more: true`：它自己停下来了，事还没完——派出去的（子智能体、工作流、别的会话）还没都回来，回来了接着还有一轮；要说「做完了」的等后面那个不带 `more` 的，或者 `rest`。`start`：这一轮从历史第几条开始（`sessions.branch` 的 `at` 用它）。存档里（`sessions.get` 的 `history`）这一轮第一条用户消息记着 `x_edith_at`（开始，Unix 毫秒），最后那条回答记着 `x_edith_steps`：每一步 `{type: text / thinking / tool, at, ms, call?, ok?, lines?, media?}`，停下、出错的末尾多一条 `{type: end, at, stopped, error, fault?}`。给界面画时间线用，发给模型前去掉 |
| `agent` | Agent | 一个子 Agent 派出来、开始、开始 / 用完一个工具、交回、没做成、被停掉、被打回（状态变了就推一次） |
| `changed` | `{what, by}` | 会话本身变了，不在哪一轮里（`turn` 是空的）：`what` 是 `list`（名字、置顶、排着的话，或者多了一段）/ `prefs`（选的模型、权限）/ `history`（截过、换了分支：重新取）/ `files`（改动退回了）/ `gone`（删了）/ `models`（模型表变了，不属于哪段会话，`session` 是空的）/ `branch`（工作目录换了 git 分支，新的在 `branch` 里，`session` 也是空的）；`by` 是谁改的（自己改的不推给自己）。**不算在 `*` 里**，要就写明：`["*", "changed"]` |
| `rest` | `{}` | 说过 `more`，可是不会再有一轮了：派出去的都被用户停了（不在哪一轮里，`turn` 是空的）。和 `changed` 一样不算在 `*` 里 |
| `agent.event` | `{agent, type, data}` | 子 Agent 干活时的一步：`type` 是 `text` / `thinking` / `tool` / `result` / `notice`，`data` 同主会话的这几种事件（在等额度的 `notice` 也带 `quota`）。`text` / `thinking` 带 `apart: true` 的是重写的那一遍的开头，另起一段（前面多一个空行，不认这个字段的照样往后接）；运行记录里那一段也带 `apart` |

**Agent**：`{id, name, role, task, session, parent, call, slot, kind, depth, state, started, finished, steps, activity, reply, usage, inbox}`（`usage`：用的哪个模型、到现在各段请求加起来 `{model, requests, promptTokens, generatedTokens, cachedTokens, promptTime, generateTime, waits}`，第一段请求回来之前只有 `model`；`inbox`：它还没看的追加指示 `[{id, text}]`）——`parent` 是派它的上级子 Agent（主智能体派的是 `null`），
`call` 是派它的那个工具调用（上级的 `delegate_task` / `run_parallel_tasks` / `run_workflow` 的调用 id），`slot` 是那一批里第几个，`kind` 是 `delegate` / `parallel` / `workflow`；
`state` 是 `waiting`（排队等名额或打回后等着）/ `running` / `done` / `failed` / `stopped`；`activity` 是 `{kind: generating / tool / queued / quota, title?, of?, resumeAt?}`（`title` 是工具名；`quota` 是在等额度恢复，`state` 还是 `running`，`of` 是缺什么（同 `notice` 的 `quota.kind`，`network` 是在等网、`busy` 是在等服务缓过来）、`resumeAt` 是什么时候再试，不等了就换成别的）；
`reply` 是它最后交出的话（没做成的是原因）。状态一变 EDITH 就把它连同运行记录 `transcript`（`[{type: text / thinking, text} | {type: tool, call, name, arguments, status, result}]`，每一条都带 `at`（开始，Unix 毫秒）和 `ms`（多久；工具还没跑完时没有））
存进 `<项目数据目录>/agents/<会话>/<id>.json`，界面重新打开时从这里读回来（打回要的上下文只在这个进程里）。

想边生成边说话的语音能力订 `text` 和 `done`；界面订 `*`；只关心结果的订 `done`；要画子 Agent 的（Agent 树）再订 `agent`、`agent.event`。

## 8. 配置：`capabilities.json`

三层，合起来用（同 Claude Code）：**全局** `~/.edith/capabilities.json`（`EDITH_HOME` 换了就跟着换；所有目录都接）→ **项目**
`<工作目录>/.edith/capabilities.json`（提交进仓库，大家共用）→ **本地** `<工作目录>/.edith/capabilities.local.json`（只给自己，不提交）。
同名的后面盖前面；只写 `{"name": "x", "disabled": true}`（没有 `command`）就是改前面那层的 x，别的照旧。

每一项是「起哪个程序」，程序起来后自己连进大脑的套接字（[§3](#3-生命周期)）：

```json
{"capabilities": [
  {"name": "ear", "command": "python3", "args": ["-u", "/opt/ear/ear.py"], "env": {"EAR_DEVICE": "0"}, "cwd": "/opt/ear"},
  {"name": "ws", "command": "edith-websocket", "args": ["--listen", "0.0.0.0:7789", "--token", "…"]},
  {"name": "mic", "command": "edith-connect", "args": ["mic"]},
  {"name": "phone", "command": "edith-websocket", "args": ["--listen", "0.0.0.0:7790", "--token", "…"],
   "permissions": {"sessions": "read", "tools": "read", "relay": {"ask": true, "tools": ["web_search", "fetch_url"]}}},
  {"name": "old", "command": "…", "disabled": true}
]}
```

| 字段 | 说明 |
|---|---|
| `name` | 能力名：只留字母、数字、`-`、`_`，最长 24 个字符 |
| `command` / `args` / `env` / `cwd` | 怎么起它。`command` 是光秃秃的名字时先找装好的工具（`~/.edith/tools/`），再找 PATH，都没有而 edith.tools 里有就下载（[§8.4](#84-共用的工具edithtools)）。`cwd` 默认是工作目录 |
| `restart` | 连接断了要不要重起，默认 `true` |
| `permissions` | 它能做什么（[§8.1](#81-权限permissions)），默认全开 |
| `disabled` | `true`：不接 |

命令行（默认改本地那层，`--project` 改项目那层，`--global` 改全局那层）：

```
edith capabilities                                  列出能力（三层合起来的；会先接上它们，看得到动作、感知、订的事件）
edith capabilities add <名字> <命令> [参数…]         接一个能力（起它、它连得进来才记进配置）
edith capabilities remove <名字>                     去掉
edith run                                           一直开着，只听能力的
edith run --idle                                    同上，但不新开会话（没有焦点会话，能力用 sessions.create 自己建；Friday 的网关这样起大脑）
edith run --idle --linger 1800                      同上，没有连接（按配置起的不算）、没在干活半小时就退出
```

这个目录有大脑在跑时，`edith capabilities` 不另起一份（独占的设备会撞），`add` / `remove` 只改配置，那个大脑重启后生效。

### 8.1 权限（`permissions`）

大脑只有套接字这一个接口，权限都在这里定（令牌定身份，[§1](#1-传输大脑的套接字)）。配置里每个能力可以写：

| 字段 | 取值 | 默认 | 管什么 |
|---|---|---|---|
| `sense` | `true` / `false` | `true` | 能不能 `sense` |
| `ask` | `true` / `false` | `true` | 能不能 `ask` |
| `sessions` | `"none"` / `"read"` / `"all"` | `"all"` | `read`：`sessions.list`、`sessions.get`；`all` 再加 `sessions.create`、`sessions.focus`、`sessions.stop` |
| `events` | `true` / `false` | `true` | 收不收订阅的事件（自己 `ask` 的那几轮总能收到） |
| `tools` | `"all"` / `"read"` / `"none"` / `["名字", "前缀*", …]` | `"all"` | 它交来的话，那一轮能用哪些工具。`read`：只读的——自带的看、找、搜、搜网页、看网页，能力写了 `readOnly` 的动作，MCP 写了 `readOnlyHint` 的工具；不许的工具不交给模型，硬调也拒绝。许了的照样要过审批（[§6.5](#65-approve请求)）；不是 `all` 的那一轮不能访问本机 / 内网 |
| `relay` | 上面几项 | `{sense, ask, events: true, sessions: "read", tools: "read"}` | 它替别人开的中转连接（`as`）的权限；不会比它自己的大（两边的 `tools` 都收窄了的，要两边都许才能用；握手里的 `grant.tools` 这时是 `{"both": [一边, 另一边]}`） |

主令牌的连接（终端、桌面端）全部都能。越权的请求回 `-32006`。`tools` 不是 `all` 或 `sessions` 不是 `all` 的是**客人**，只用自己名下的会话（[§5](#5-会话与焦点)）。

项目、本地两层的配置（这里的和 [§9](#9-mcp-服务) 的）会起程序，要先**信任这个目录**才读：终端里起 edith 时列出要起的命令问一句，
或 `edith trust` 看过再信任；按内容的哈希记在 `~/.edith/trust.json`，内容变了（git pull 拉来新命令）要再信任。没信任时只用全局那层。

### 8.2 在跑的大脑（`instances/`）

每个在跑的大脑写一份 `~/.edith/instances/<目录的键>-<进程号>.json`（只有本用户能读）：

```json
{"id": "3f9a0c1b2d4e5f60", "workspace": "/Users/me/project", "pid": 4242, "version": "0.1.0",
 "address": "127.0.0.1:52710", "token": "…", "started": "2026-10-24T15:02:11+08:00",
 "capabilities": ["ear", "ws"], "endpoints": [{"capability": "ws", "kind": "websocket", "url": "ws://127.0.0.1:52731"}]}
```

`address` / `token` 是大脑的套接字和主令牌（[§1](#1-传输大脑的套接字)）；`endpoints` 是能力报的入口。进程没了的登记在 `edith instances` 列出时清掉。
想找某个目录的大脑、它的 WebSocket 地址，读这里。

### 8.3 共享设备

同一时间只能被一个进程打开的设备（麦克风、摄像头、串口……），几个目录的大脑经 `edith-connect` 共用一个设备服务：
设备服务连到每个大脑的套接字，当前大脑、设备忙（`-32005`）、动作带上是哪个大脑（`act.params.brain`）。
见 edith.tools 的 [DEVICES.md](https://github.com/integemjack/edith.tools/blob/main/docs/DEVICES.md)。

### 8.4 共用的工具（edith.tools）

[integemjack/edith.tools](https://github.com/integemjack/edith.tools) 放大家共用的程序：`edith-websocket`（远程能力的中转）、
`edith-connect`（共享设备）、`edith-friday`（Friday 客户端的网关）。每个工具是独立的工程、各自发版（标签 `<工具>-vX.Y.N`，
Release 上是这个工具每个平台一个包）；固定的 `index` Release 上的 `index.json` 列出每个工具最新的版本和包：

```
edith tools                    可装的和装了的（版本、有没有新的）
edith tools install <工具>…     下载、核对 SHA-256、装到 ~/.edith/tools/<工具>/
edith tools update <工具>…      装过的、有新版的才装，没新的什么也不说；`edith` 是它自己（见 EDITH.md「升级」）
edith tools remove <工具>
edith tools run <工具> [参数…]  跑装好的（和 edith 放在一起的也算）；没装就说没装，退出码 1
edith tools have <工具>         「平台 版本」，没装的版本是空的
edith tools take <工具> <版本> <SHA-256>   装标准输入送来的包：客户端替上不了 GitHub 的远程机器下好了送过去
```

能力配置里写了 `edith-connect` 这样的名字、本机又没有时，大脑当场下载。`EDITH_TOOLS_INDEX` 可以换索引（网址或本地文件）。

## 9. MCP 服务

[MCP](https://modelcontextprotocol.io) 服务只会被调用、不会主动说话，所以不做成能力：大脑**直接读配置**连（stdio 或 Streamable HTTP），
和 Claude Code 一样的写法、一样的三层——全局 `~/.edith/mcp.json` → 项目 `<工作目录>/.mcp.json`（提交进仓库）→ 本地 `<工作目录>/.edith/mcp.local.json`：

```json
{"mcpServers": {
  "github": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-github"], "env": {"GITHUB_TOKEN": "${GITHUB_TOKEN}"}},
  "docs": {"type": "http", "url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${DOCS_TOKEN}"}},
  "old": {"disabled": true}
}}
```

字符串里的 `${VAR}`、`${VAR:-默认}` 换成环境变量。工具在模型那里叫 `<服务名>__<工具名>`；写了 `readOnlyHint` 的算只读（[§8.1](#81-权限permissions)）。
服务**用到时才起**：工具清单缓存在 `~/.edith/mcp-cache.json`，系统提示里只列名字，模型取回（`load_tools`）或调用时才连上。
能力的动作也一样按需：系统提示里只列名字和一句用途，模型取回后才拿到完整的参数定义——所以动作的 `description` 第一句要写清它做什么。

```
edith mcp                                           列出 MCP 服务和它们的工具（会试连一下）
edith mcp add <名字> <命令> [参数…]                  加一个本机的（连得上才记；默认本地那层，--project / --global 同上）
edith mcp add-url <名字> <地址> [--header "名字: 值"]  加一个 HTTP 的
edith mcp remove <名字>
```

想要双向（MCP 服务也能主动说话），就照本协议写能力。

## 10. 安全

配置里的能力默认是**受信的本机程序**：权限全开时它能以用户的名义让大脑做任何事（大脑能读写文件、跑命令）。
只接你信得过的能力，不全信的用 `permissions` 收窄（[§8.1](#81-权限permissions)）。
大脑的套接字只听 `127.0.0.1`；专用令牌只交给大脑起的那个程序，主令牌写在只有本用户能读的登记里。
把大脑开到网络上的能力（比如 WebSocket 中转）要自己管好认证（不是只听本机就必须设令牌），它替远程设备开的连接用 `as`，
权限按 `permissions.relay`（默认只读的工具、只看会话）。

## 11. 最小的能力（Python）

```python
import json, os, socket

# 大脑起它时给地址、令牌、名字：连进大脑的套接字，第一行报令牌
host, port = os.environ["EDITH_ACCESS"].rsplit(":", 1)
connection = socket.create_connection((host, int(port)))
reader, writer = connection.makefile("r", encoding="utf-8"), connection.makefile("w", encoding="utf-8")

def send(message):
    writer.write(json.dumps(message, ensure_ascii=False) + "\n")
    writer.flush()

send({"jsonrpc": "2.0", "method": "auth", "params": {"token": os.environ["EDITH_ACCESS_TOKEN"]}})
for line in reader:
    message = json.loads(line)
    method = message.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": message["id"], "result": {
            "protocolVersion": "1",
            "name": os.environ.get("EDITH_CAPABILITY", "hello"),
            "capability": {"title": "问候"},
            "actions": [{"name": "greet", "description": "跟人打招呼",
                         "parameters": {"type": "object", "properties": {"who": {"type": "string"}}, "required": ["who"]}}],
            "receives": ["done"]}})
    elif method == "initialized":
        # 主动说一句：大脑会在焦点会话里开始一轮
        send({"jsonrpc": "2.0", "method": "sense", "params": {"text": "我上线了，有什么要我做的？", "kind": "event"}})
    elif method == "act":
        who = message["params"]["arguments"]["who"]
        send({"jsonrpc": "2.0", "id": message["id"], "result": {"text": f"已经跟 {who} 打过招呼"}})
    elif method == "event" and message["params"]["type"] == "done":
        print("大脑说：", message["params"]["data"]["answer"], flush=True)
    elif method == "shutdown":
        break
```

接上：`edith capabilities add hello python3 -u hello.py`，然后 `edith run`。

## 12. 版本

`protocolVersion` 是 `"1"`。以后加的字段、方法、事件类型都是可选的：**不认识的字段忽略、不认识的通知忽略**，老的能力照样能用。
要改动已有字段的意思时才升版本号。

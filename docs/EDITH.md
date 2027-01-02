# EDITH：下一代的大脑（原型）

用户 2026-10-24 定：服务端不再集成桌面端程序。把它想成一个**能自己干活的大脑**，开放对外接口；助手、聊天渠道、浏览器、
本地模型、通话、桌面客户端这些都是**能力**（四肢）——没有能力也能干活，接上能力更强。名字叫 **EDITH**。

能力和大脑之间是**双向、实时**的：能力能主动把内容推给大脑（这是它和 MCP 的根本区别：MCP 只能被大脑调用），
大脑能让能力做动作、把干活的过程实时推给它。**大脑只有一个接口——本机套接字**：所有能力（配置里大脑起的程序、终端、
远程设备经中转、共享设备）都从它连进来，都是一级能力，令牌定了每条连接能做什么。MCP 服务只会被调用，不做成能力：
大脑直接读 `.mcp.json` 连。大脑自己会搜网页、看网页。

同一个目录怎么一起干、会话放哪、配置分几层，照 Claude Code 的做法（2026-10-24 定）：会话在项目外面、不加锁、
改文件前要读过且没被别人改过、worktree 要你说才开、配置分全局 / 项目 / 本地三层。

## 结构

```
            ┌──────────────────── EDITH（edith）─────────────────────┐
 终端 ─────▶│ 调度 mind：会话、急缓（打断 / 补充 / 排队 / 记下）、事件  │
            │ 大脑 brain：调模型（流式）、用工具，直到交付               │
            │   ├─ 自带工具 tools：读写改文件、找、搜、跑命令；web：搜网页、看网页 │
            │   ├─ MCP 服务 mcp：读 .mcp.json 直接连                     │
            │   └─ 能力 capabilities：能力协议，双向 ◀── 套接字 instance ◀──┼── 每条连接一个能力（令牌定权限 permissions）：
            └──────────────────────────────────────────────────────┘      配置里的程序（起它、它连进来）、edith attach、
                                                                           edith.tools：edith-websocket（替远程客户端各开一条，as）、
                                                                           edith-connect（设备服务连各个大脑）
```

- **大脑**（`src/brain.rs`）：一轮对话。决定都在 friday.core（子模块 `core/`，Friday 的 Swift / Qt 两端也用它）：
  对话循环 `engine_loop`、请求体 `chat_request`、流式解析 `chat_stream`、复读 / 截断 / 上下文压缩；调模型的 HTTP（ureq）EDITH 自己做。
- **调度**（`src/mind.rs`）：一个会话同一时间只干一轮；正在干的时候新来的话按急缓处理；干活过程推给收听者（终端、能力）。
- **自带工具**（`src/tools.rs`）：工具定义和说明来自 friday-core 的 `tool_defs` + `prompts/prompts-tools.md`，执行用 `tool_files`、`file_edit`、`file_search`、`shell_rules`。
  改文件（`write_file`、`edit_file`）前，这个会话要读过它、读完之后没被改过（别的大脑、命令、用户），不然让模型先重读——不靠锁。
- **网页**（`src/web.rs`）：`web_search` 同时查 Bing、DuckDuckGo、百度（照 Friday 的做法：按浏览器的样子请求、各自解析、轮流合并去重；
  `config.json` 写了 `"searxng"` 就只问它）；`fetch_url` 按页面编码解码，取标题、正文（标题层级、列表）和编号的链接，
  要 JS 才有内容的页面、回 403 / 429 / 503 的挡爬虫页（Cloudflare「请稍候…」）用本机的 Chrome / Edge 无头渲染后再读
  （渲染时用普通浏览器的 UA、关掉自动化标记，不然也会被挡）。
- **MCP**（`src/mcp.rs`）：读 `~/.edith/mcp.json`、`.mcp.json`、`.edith/mcp.local.json` 直接连，客户端是 friday-core 的 `mcp_client`。
- **权限**（`src/permissions.rs`）：主令牌（登记里，给自己开的程序）全权；配置里的能力各发专用令牌，名字由大脑定，权限按 `permissions`；
  中转的子连接（`as`）权限收窄。一轮能用哪些工具看交来这句话的连接。
- **能力**（`src/capabilities.rs`、`src/protocol.rs`）：[能力协议](CAPABILITY-PROTOCOL.md)，开放接口；配置里的程序由大脑起、等它连进来，断了重起。
- **套接字**（`src/instance.rs`）：127.0.0.1 随机端口 + 令牌；在跑的大脑登记在 `~/.edith/instances/`。
- **worktree**（`src/worktree.rs`）：`-w` 时开，退出时没改东西就删掉。
- **工具下载**（`src/downloads.rs`）：共用的工具在 [edith.tools](https://github.com/integemjack/edith.tools)，`edith tools` 或要用时自己下，`edith tools update` 只在有新的时候下。

## 按目录工作

`edith .`：一个大脑管一个目录（工作目录）。工作目录是从当前目录往上找到的第一个有 `.edith/` 的目录，**到 git 仓库的根为止**
（git worktree 的根也算，所以每个 worktree 自成一个工作目录）；都没有就是当前目录。

目录**不加锁**，同一个目录可以开几个大脑一起干：会话各是各的文件（在 `~/.edith/projects/` 下，不在项目里），
改文件前要读过、读完之后没变过（被别人改了就重读再改），不会互相盖掉。
界面和网关起的（`run --idle`）只有一个：几个界面同时打开、起它的那头在它登记之前就断了又来接的，后起的那个看到已经有了就退，
大家接的是同一个——各接各的话，互相看不到在做什么，断开前交的那句也会被另一个再做一遍。

要并行又互不干扰时，**自己选** `-w`（`--worktree`）：开一个 git worktree（`<仓库根>/.edith/worktrees/<编号>`，分支 `edith/<编号>`，
从 HEAD 开）去那里干；在子目录里起的对应到 worktree 的同一个子目录。退出时没改东西（没有没提交的改动、分支上没有新提交）
就把 worktree 和分支删掉；改了的留着，告诉你怎么合并。`.edith/worktrees/`、`.edith/*.local.json` 自动写进仓库的 `info/exclude`。
worktree 里的会话记在仓库名下，回到仓库 `-c`、`edith sessions` 都找得到，worktree 删了也还在。被强行结束（没机会清）留下的，
`edith worktree` 看、`edith worktree prune` 清掉没改东西的。想接到正在跑的那个大脑上（共用它的会话和能力）用 `edith attach`。

## 信任与审批

照 Claude Code 的做法：

- **信任目录**（`src/trust.rs`）：项目、本地两层的能力和 MCP 配置会起程序，别人的仓库里写什么命令一跑就以你的身份执行。
  所以先信任才读：终端里起的会列出要起的命令问一句，不在终端里的只提醒；`edith trust` 看、`edith trust --yes` 信任、
  `edith trust revoke` 收回。按这几个文件内容的哈希记在 `~/.edith/trust.json`，内容变了要再信任；自己用 `edith capabilities add`、
  `edith mcp add` 改的照旧信任。
- **审批**（`src/approval.rs`）：写文件、改文件、跑命令、没说自己只读的能力动作和 MCP 工具；读工作目录外的、敏感的
  （`~/.ssh`、`.env`、密钥、`~/.edith`）；打开新网站（网址本身就能带数据出去）；访问本机 / 内网（防 SSRF，每一跳都看）——都先问。
  敏感的、在不在里面都按真正在哪看：链接指过去的、`..` 绕出去的也算。
  终端里打 `y` 这次行、`a` 这个会话里都行、`n 原因` 不行；能力交来的那一轮问声明了 `approves` 的全权能力
  （[协议 §6.5](CAPABILITY-PROTOCOL.md#65-approve请求)），`edith attach` 接上来的终端也能批。没人能批的就不做（`edith run` 一直开着的大脑等能批准的连上来，不限时；命令行里跑的最多 10 分钟）。
  `--auto`（或 `EDITH_PERMISSION_MODE=auto`）不问；`~/.edith/config.json`：
  `{"permissions": {"mode": "ask"|"auto", "allow": ["run_shell(git status*)", "fetch_url(github.com)"], "deny": ["run_shell(rm *)"], "additionalDirectories": ["~/notes"]}}`，
  deny 什么时候都挡。只认全局的 config.json：项目里的配置不能替你放开权限。
- **权限模式**（同 Friday，全权的连接 `sense` 时带 `mode`；Friday 客户端经 edith-friday 带上会话上选的）：`auto` 只问删除类、往系统目录写、装软件改系统设置的
  （friday-core 的 `approval`）；`plan` 先给计划（系统提示加计划模式那段，不追「只交了方案」的提醒），照上面的规则问；`full` 都不问。
  访问本机 / 内网，`full` 不问（跳转过去的也照开），别的模式都问；读敏感的文件什么模式都问；deny 照样挡。MCP 服务的配置写了 `"autoApprove": true` 的，它的工具不问。
  一轮做到一半在会话上改选了（客户端的 `sessions.prefs`、Friday 那边写进 `friday.json` 的），下一步就照新的，派出去的子智能体也是；没改过照交来时带的。
- **客人的会话**：权限不全的连接只用自己名下的会话，话不进主人的会话（防借权注入），也看不到主人的对话。

## 按需加载（工具、MCP、技能）

照 Claude Code（`src/deferred.rs`、`src/skills.rs`）：工具定义很占地方——说一句「你好」原来 4.8k token 里八成是工具定义，接一个 14 个工具的
MCP 服务每次请求再多 2.1k，而大多数用不上（改完实测：「你好」3.9k，接着那个 MCP 服务 4.1k，只多 0.2k）。
- **一直给的**：自带工具（同 Friday v2.92 去掉 `get_current_time`，`web_search` / `fetch_url` 按需）、`delegate_task`、`load_tools`（有技能时还有 `use_skill`）。
  `read_history` 只在会话折叠过之后给（按需清单里也不列：第一处折叠的位置补一次调用）。
- **按需的**：能力的动作、MCP 服务的工具、派子智能体的其余工具（`run_workflow`、打回、看记录、追加指示、停掉）、会话之间的四个（见「会话之间」）。
  系统提示里只列「名字（一句用途）」；模型用 `load_tools` 取回（写工具名、能力 / MCP 服务的名字取回它的全部、或者带 `*` 的前缀），
  取回后这个会话里一直给；派过子智能体的会话自动给管理用的那几个；直接调了没取回的也照样做。取回过的从历史里算，按第一次的先后接在后面，
  前面那一大段不变，服务商的提示词缓存不用重算。
- **MCP 服务用到时再起**：起来时不连；工具清单按配置的哈希记在 `~/.edith/mcp-cache.json`，取回它的工具、或者调用时才连上，连上后刷新缓存；
  没连过的服务清单里写「还没连过」，`load_tools` 写它的名字就连上。
- **技能**：`<名字>/SKILL.md`（开头 YAML 头 name / description，和 Claude Code 的 Agent Skills 通用），从项目的 `.edith/skills/`、`.claude/skills/`
  （要信任这个目录）、`~/.edith/skills/`、`~/.claude/skills/`、Friday 的 Skills 目录找。系统提示里只列名字和用途，用到时 `use_skill` 读全文；
  技能文件夹里的脚本、参考资料读的时候不算工作目录外。`edith skills` 列出来。
- **插件**（`src/plugins.rs`；装、关、卸由 edith-friday 管，在 `~/.edith/friday/plugins/`）：里面的命令、技能直接从它的文件夹读，名字是「插件:名字」；
  写着的 `${CLAUDE_PLUGIN_ROOT}` 换成它的文件夹（正文、!`命令`、allowed-tools 都换）。Claude Code 的插件照样能用。`edith --pack` 把开着的整个带到另一台。
- **工具合并**（`src/merge.rs`，同 Friday v2.90）：发给模型的同一组合成一个，参数取并集、靠参数选——`search_files` 给 `keywords` 是按关键词搜
  （`search_keywords`），`find_files` 不给 `pattern` 是列目录（`list_directory`），`delegate_task` 给 `tasks` 是并联派（`run_parallel_tasks`）。
  调进来时换回细分的，权限、批准、钩子、执行都按它；旧名照样能调，限定工具的列表里写合并名也认。edith-friday 的管理类动作在网关那边合
  （`create_tool` 同名就是改、`manage_tools`、`manage_providers`、`manage_commands`）。
- **系统提示不放会变的东西**：时间、记忆条数这类每轮都变的不写进去，前缀每轮一样，服务商的提示词缓存、本地模型的
  KV 缓存才接得上。时间附在交来的每段话、派给子智能体的任务后面（`edith.now`：「（发出时间：2026年10月29日 星期四 15:40）」，存进历史）；用户那边和这台机器不在一个时区时写用户的，带上机器的（`clock.rs`）。

## 交付检查

照 Friday（`src/checks.rs`，规则在 friday-core 的 `delivery`）：一轮快结束时便宜地「起疑」，追一条提醒让智能体自己对照用户的原话判断，每种一轮最多一次：
- 写了代码、配置（`.py`、`.rs`、`.json`……），写完之后没有运行或读回确认 → 先验证再汇报（用户说了「不用运行」的不催）；
- 用户交代的是要做的事，交回来的却是方案、建议、「要不要我…」，这一轮又没真正动手 → 对照原话分析，该做就做完再交付；
- 只说了一句下一步（「接下来改 a.rs」）就结束了 → 接着做；
- 发现了问题却问用户要不要修 → 是自己做出来的、修法明确就修完。

## 子智能体与工作流

照 Friday（`src/team.rs`，规则在 friday-core 的 `agents`、`delivery`、`liveness`）：
- `delegate_task`（给 `tasks` 是并联，内部是 `run_parallel_tasks`）：派临时子 Agent。主智能体派的**在后台跑**，立刻返回 id，这一轮可以先结束；做完的结果作为一段话交回
  这个会话（正在干活就补充进这一轮，闲着就开始新的一轮去验收）；一次并联派出的全部做完一起交回，排着的几段交回也并成一轮
  ——一个回来开一轮验收，每轮都要把整段上下文再发一遍（真模型测：6 次请求 3.2 万 token → 4 次 2.1 万）。子 Agent 也能往下派（最多 3 层），等下级做完再返回。
- `run_workflow`：主智能体给出目标和步骤（任务、验收标准 `check`、依赖 `after`），依赖都做完的同时开始，写了 after 的带着前面的结果再开始，
  前置没做成的不做；全部结束后各步结果连同验收标准一起交回验收。任务里说要用前面的结果（「根据上一步…」）却没写 after 的退回去让它补上
  （真模型测时 glm-5.3-flash 三步都没写 after，结果同时开始）；没起名字的步骤用它的 id 当名字。
- `rework_agent`：验收不合格打回，原来那个子 Agent 带着它的上下文接着改；同一轮打回的几个都改完一起交回。
- **两种工作方式**：原来的（主智能体需要时自己派，`run_workflow` 按需取回）；**工作流**（`edith --workflow`，或 `sense` 带 `team: "workflow"`——
  Friday 的任务模式选「工作流」）：`run_workflow` 直接给主智能体，系统提示接上 `edith.workflow-mode`——要动手做的事先定完整流程交给子 Agent
  并联 / 串联去做，回来逐步验收、不合格打回，全部合格才交付；闲聊、一两句能答完的照常直接答。子 Agent 两种方式下一样。
- `read_agent_log`、`message_agent`、`stop_agent`：看运行记录、追加指示、停掉（停掉工作流的 id 就停整个工作流）。停下这一轮（Ctrl+C、`sessions.stop`）时它派出去的也停。
- 排着的话照轮到时会话上选着的模型、权限做；停下时用户说了还没轮到的几句还给叫停的界面，不丢。
- 还没交回的、排着还没轮到的话记在 `sessions/<id>.ledger`（锁着，都空了删掉）。大脑中途没了会留下来：下次读这段会话时接进历史（派出去的一句：做完的带结果、没做完的写明；话照原样），`agents.list` 里没做完的是 `failed`。
- **「这个会话里都行」**（`src/rule.rs`）放开的是点的那一类，问的时候就说明是什么（`approve` 的 `always`）：命令是一字不差的那一条；网页是那个网站；
  写、改是这个项目里（或者加进来的那个目录里）的文件，写到别处的、敏感的只是那一个文件；读工作目录外的是那个目录；能力的动作、MCP 工具是那个工具。
  同一段会话里正等着的同类（几个子智能体一起来问的）一起放行。等着时改选了权限（计划 → 自动、完全）、设置里放开了规则也一样：照新的不用问的直接做，
  敏感的文件、`deny` 拦着的、钩子一定要问的接着等。记在这段会话的设置里（`friday.json` 的 `settings.<id>.allowed`），重启了、换个界面也算，
  子会话、分出去的不带。`sessions.prefs` 里看得到、收得回，从那里加不进去。客人的、藏起来的会话（用户看不到，收不回）只记在内存里。
- **大脑重启以后**（`src/again.rs`，`edith run` 起来、开门之前做）：
  - 停在那儿等人的一轮（批准、提问、要密钥、等额度）停下时把那一刻记在 `sessions/<id>.going` 的最后一行（`paused`：界面看得到的事件、手上还没做的几个调用、用量；等额度的还有 `quota: {kind, resumeAt, key}`——等到几点、哪家的（同 `service-usage.json` 的键），
    大脑没在跑时 edith-friday 照它到点把大脑叫起来，派出去的那份也记）；
    再起来接着等，轮次和卡片的编号不变，同一批里做完的几个不再做。它还没再问起时就答了的收着。等到了先记下来再去做，不会做了又问一遍。
  - 主智能体派出去的子智能体各记一份（`agents/<会话>/going/<id>`，交回了删），停在那儿等批准、等额度的一样接着等。
    一起交回的（并联派的、同一轮打回的、工作流）只要有一个停着就整批接回来：做完了的先记着，断在半路的算没做成，没轮到的步骤照样往下做，最后一起交。
    没有停着的和以前一样，告诉主智能体没做完。时限从头算。
    子智能体自己又往下派的也各记一份，上面那个最后一行记着在等哪几个（`awaits`）：下面（几层都算）有一个停着，就连同上面的整串接回来，
    上面那个走回派活那一步接着等它们，不重新派；下面没有停着的，上面那个也算断在半路。等着下面的批准时，上面那个的时限也不走。
    助手那段（藏着的，`owner` 是 `#…`）派出去的也接，它自己断了的那一轮、排着的只记进历史，由 edith-friday 接。
  - 客人的会话（权限收窄了的能力、经中转连进来的）一样接。能用的工具是当时的和现在配置的都许的那些：重启前收窄了的跟着收窄，不会放宽；
    那个能力去掉了、关掉了的不接，留在历史里。
  - 用户说了还没轮到的话（24 小时内的）照旧一句句轮到；轮到了、还在等能力起来的那句也算（答应收下之前先写进 `sessions/<id>.ledger`）。
  - 做到一半断了的那一轮（可能已经动了东西）留给用户点「接着做」；后面排着话的，那一轮接进历史，第一句后面附一句「做到一半退出了，先看看做到哪」。
    **开着「自动继续」（`autoContinue`）的自己接**：断了的那一轮接进历史，马上新开一轮「接着做完上一轮」（来源的 `kind` 是 `next`），
    先叫模型看看做到哪了再接着做；派出去的断在半路的也一样。
    派出去的几个里有断了的、也有停在那儿等的：不等那几个，这就接着派，记进历史的那句写明「不在上面的还在接着做，别重新派」；都只是停着的不另开一轮，等它们交回。还欠着别的会话回话的，这一轮做完照样送回去。
    不自己接的：隔了 24 小时、方案模式、终端里打的、同一件事连着断了 2 回（别是它把大脑弄没的；用户又说了话重新算）。
  - 不接的：没有界面能答的（终端里打的）；连着 3 次都没等到人就又没了的（别是接它把大脑弄没的）。
- 子 Agent 看不到对话：系统提示（`edith.sub`）写明它是临时子 Agent、交回结果的格式（结论 / 依据 / 改动 / 未完成与风险），任务后面附用户的原话。
  交回前自己查一遍（没写结果、只说下一步、只交方案、写完没验证 → 原地打回），打回后重写了一遍的只交新写的那段，交给上级的结果后面附验收提示；结果太长的全文存进 `~/.edith/projects/<目录>/agents/`。
- 派几个就同时跑几个，限的是请求（`src/gate.rs`，同 Friday）：每个模型先同时发 4 个（模型上的 `maxConcurrency` 能改），被限流就减半，不够用又没被限流就慢慢加；
  跑命令、等下级、等确认时不占。排队时主智能体最先，其次层数深的；排着的子智能体状态是 `waiting`。工具权限、审批照派它的那一轮。子 Agent 只在这个进程里活着（打回要它原来的上下文）。
- 给界面看的（Friday 的 Agent 树、卡片里的运行记录）：推 `agent`（谁、谁派的、哪个调用派的、状态、在做什么）和 `agent.event`（它的每一步）事件，
  状态一变把运行记录存进 `projects/<目录>/agents/<会话>/<id>.json`；`agents.list` / `agents.stop` / `agents.send` 列出、停掉、追加指示（协议 §4.4）。
  追加的指示：它用完一个工具就看；写着最后那段（或者那段在等额度、等网）时来的，写完看到，接着做一段、重写一遍再交；正要交回的那一下不再收，回「已经交回了」。
  在等额度的先把停在哪记进草稿再告诉界面在等，大脑没了也接得着，还没看的指示编号不变。状态一次只报一份，后报的总是新的。
  看过的也记在运行记录里（`told`）：断在半路要重派时，和还没看的一起写进给主智能体的那句「中途补给它的话」。

## 会话之间

一段会话里能开别的会话、看它们、互相发话（`src/between.rs`；`create_session`、`send_to_session`、`read_session`、`list_sessions`，按需取回）。
和子智能体不一样：开出来的是真的会话，用户能打开、自己接着和它聊，一直留着。

- **子会话**：会话里开的记着 `parent`，界面上缩进列在它下面；用户自己也能在一段会话下面开（`sessions.create` 的 `parent`）。
  最多往下 3 层，一段下面最多同时有 8 段在做。上面那段删了，下面的留着。
- **发话**：发过去的一句就是那边的一轮（来源写着是哪段会话）。那边在做的正好是这段会话交的事就补充进去，在忙别的就排着。
  那一轮连同它派出去的做完，回答自动送回来，像子智能体交回那样；送回来引起的那一轮不再回过去，所以不会没完没了。
  没有用户说话时一来一回加起来最多 30 次。
- **权限**：那边用自己选的模型；权限模式取两边严的那个，发话绕不过去。子会话开的时候照抄上面那段的设置。
- **停下**：停发话的那段，回答来了只记下、不接着做；停、删被叫的那段，等着的那边会知道。大脑中途没了，等着的那句写成「没回话」。
- **用户提到的**：话里写着 `会话「甲」（1a2b3c4d）`（edith.build 的输入框里 `@` 它写成这样），这一轮就直接给 `send_to_session`、
  `read_session`，不用先取；起标题时去掉编号。
- 只管这个目录的会话；子智能体、客人的会话没有这几样。

## 上下文太长时（同 Friday v2.86）

会话存档（`sessions/<id>.jsonl`）里是**原样**的历史，只追加——Friday 网关显示、截短 / 分叉、`read_history` 都看它；一轮开头那条用户消息带
`x_edith_turn`（第几轮，交给模型前去掉；同样去掉的还有 `x_edith_at` 这一轮什么时候开始、`x_edith_steps` 每一步的时间和结果，界面画时间线用；`x_edith_stats` 最后一次请求的用量，里面的 `turn` 是整轮合计）。交给模型的那份每轮开头由 `src/folds.rs` 照标记拼（标记记在会话的 `folds` 行里，成批改，
两次之间不变，服务商的前缀缓存一直有效；截短、换分支时作废，下一轮重新整理）：

- 没折叠的部分超过 4.8 万估算 token（`EDITH_FOLD_BUDGET` 可调，测试用）：最近一轮之前的工具结果、长参数、长回复换成摘要；
- 最近一轮本身太长：从后往前留约半个预算，更早的步骤折成摘要，这一轮折了的步骤超过 2.4 万整步省略（说明写第几轮、用 read_history 看）；
- 摘要的那些轮超过 4.8 万：最早的降成骨架（用户的话、每段回答最后的结论、用了哪些工具）；骨架超过 1.6 万：最早的整轮省略
  （后面第一条用户消息前面写一句说明和用户在这些轮里说过的话：第一条和像要求的）。

一轮里越跑越长由 friday-core 的对话循环管：会话折叠（预算 9.6 万，主智能体只折这一轮自己的步骤，子智能体整段折）+ 已折叠步骤的上限
（2.4 万，最早的整步去掉）。被服务商说超长时记下报错里的上限、压完重发一次；知道上限的发之前就压——以前在线模型撞上上限这一轮就停了。
上限从哪来（`src/limits.rs`）：用户在模型上填的（`contextTokens`，报错里学来的更小就按小的）→ 报错里学来的 → 服务商在模型列表
（GET /models）里报的，每个接口后台问一次、六小时内不再问。都没有时按 100 万显示，不提前压。

**套餐出了新模型**（`desk::adopt_new`，规则在 `friday-core` 的 `model_news`，同 Friday）：问到的列表里有以前没见过的对话模型（见过的记在
`seen-models.json`，头一回只记下）就接进来、标「新」（`fresh`），新对话默认的换成同系列的新版本。Claude Code 的由 edith-friday 网关照同样的
规则做。会话聊过一句就定在当时的模型上（记进 `friday.json`），默认以后怎么换只管新对话。按需工具按原样历史里调过的算（较早的轮次折成骨架、省略了，取回过的工具照样给）。
`read_history`（只给主智能体）：不带参数列各轮、`turn` 看某一轮的原文（完整参数和结果）、`query` 按关键词找、`offset` 分页。

## 会话改动

同 Friday 的 SessionChanges（`src/changes.rs`，存的格式一样）：这段会话（含它派的子 Agent）第一次动一个文件之前的样子是基线，
存在 `projects/<目录>/changes/<会话>/`。write_file / edit_file 写之前记；run_shell 执行前后各看一遍（friday-core 的 `file_changes`），
命令改的、删的拿执行前的行指纹到 git 的 HEAD / 暂存区找原文；没提交的（问 `git status`，最多等 0.8 秒）和命令里点名的开跑前先留一份，都没有的只知道改过。`changes.list` / `changes.diff` / `changes.revert`
列出净改动、看改动、撤销（协议 §4.4）；Friday 的文件卡片「本次会话改动」经 edith-friday 用的就是它们。
- `edith "…"` 干完一件事等派出去的都交回、验收完再退出。

## 模型、记忆、设置

- **模型**（`src/home.rs`）：`config.json` 顶层的 `baseURL` / `apiKey` / `model`（环境变量 `EDITH_BASE_URL` / `EDITH_API_KEY` / `EDITH_MODEL` 盖掉同名的）是默认的那个；
  `engines` 里还能列几个（格式同 Friday 的 EngineConfig：`id`、`title`、`baseURL`、`model`、`apiKeySecret`、`supportsVision`、`thinking`、`extraBody`……），
  密钥按名字在 `secrets.json`（`{名字: 值}`，只有自己能读；没有看同名的环境变量）。`defaultEngine` 选默认用哪个；`sense` 带 `engine` 的那一轮用那个，
  它派的子 Agent 跟着用。智能体缺密钥时用 `request_secret` 要（界面能填的才有），之后只写 `${secret:名字}`：跑工具时换成值，
  结果里的值换回名字；`mcp.json` 里也认这个写法。用户在对话里贴出来的、工具结果里出现的也自动收进库、换成名字（以前存下的对话不回头扫）。Friday 的模型菜单、设置 › 服务与密钥经 edith-friday 读写的就是这几样。
- **思考档位**：`sense` 带 `thinking`（off / low / medium / high / xhigh / max / ultra）的那一轮按它开关、分档（这个模型能调的才管用）；不带照 `enableThinking`。
- **图片**：`sense` 带 `images`（这台上的路径），模型能看图（`supportsVision`）时随这段话给它；历史里只记 `file://路径`，发请求时才读成 base64（存档不变大），
  看不了图的换成写着路径的一句话（模型能照路径调 analyze_image）。
- **能不能看图用到时才确认**（2026-11-26，同 Friday）：确认过 / 手动设过的（`visionChecked` 是「接口地址|模型名」/「manual|接口地址|模型名」）照
  `supportsVision`，没定的在线模型（顶层那个、`engines` 里的，规则在 friday-core 读引擎表时）一律先当能看；第一次带图发出去时接口说不收图
  （`chat_request::refused` 返回 `vision: false`，如智谱 coding 端点 glm-5.3 的 1210「messages.content.type 参数非法，取值范围 ['text']」）：
  这个循环里带图的消息先写上图在哪、再由 `Loop::drop_images` 去掉图接上说明（提示词 `vision.refused-images`）重发，之后工具的图也不再接上；
  这个模型记成看不了（这个进程里一份，`config.json` 里对得上的 `engines` 和顶层那个写 `supportsVision: false` + `visionChecked`，`home::remember_vision`）。
  接口收了图：在后台发一张写着随机四位数的 5×7 点阵小图核对一次（`src/vision.rs`，同 Friday 的 VisionProbe：关思考、温度 0，读对了——差一位也算——记能看，
  读不对记看不了；接口拒收图再发纯文字对照，能过也是看不了；被限流的在 120 秒里等着重发（239 上实测智谱免费模型核对时常回 429 1305）；额度、到时限还在限流、连不上算没测出来，10 分钟内不再测）。一轮做完时等核对的结果（最多 60 秒），
  核对出它其实看不了（接口把图悄悄丢了，刚才说的是猜的）：这个循环里用户发的图先用能力的 `analyze_image` 描述成文字，历史里的图都换成写着路径（和描述）的一句话、
  之后不再给它图，接一条 `vision.dropped` 接着做、让它按实际内容核对（同 Friday 的 resumeAfterDroppedImages）。
  提示词里写的是「调用 analyze_image」（同 Friday），给模型的是「<能力>__analyze_image」：模型用光名字调能力的动作时，有这个动作的能力就认成它。
- **额度用完**（`src/standin.rs`、`brain::out_of_quota`，同 Friday 的 switchForQuota）：在配好的模型里换一个接着做，历史和这一轮的计数都留着（`Loop::switch`）。
  挑法是 friday-core 的 `chooser::pick`：同一档的先、没有再找相邻的档，包月的先、按量的后，这一轮带着图时先挑能看图的；歇着的、没有密钥的、不支持工具的、
  设置里不让自动换的、Claude Code（它有自己的智能体）不算。换上的也连不上、密钥不对，十分钟里不再挑它，接着换下一个；都换不了就等原来那个恢复。
  还没恢复时，下一轮、子智能体一上来就用顶着的那个；恢复了自己用回来。等着的时候每秒看一眼：有人叫现在再试（`sessions.retry`，给了 `agent` 只叫那一个子智能体，给了 `engine` 换成那个模型）、
  `service-usage.json` 里写着恢复了（网关查余额查到的，或者别的会话用成功了）、这段会话改选了别的模型、有别的能换了，就马上接着做。
  子智能体在等的写在它的 `activity` 里（`quota`，到几点；`team::record`），不等了改回来（`standin::Waiting` 丢掉的时候），界面和常驻那份的状态板照着标；叫一次现在再试，这段会话和它派出去的一起试。
- **断网**（2026-12-28，`brain::out_of_service`；以前重试约 1 分钟就算这一轮没做成）：一段请求没连上、一个字没出来就断了，而且这家用成过
  （`service-usage.json` 里有它的 `okAt`）、现在问都问不到（`http::reachable`：GET 接口地址，回什么都算通，10 秒为限，不带密钥）——等它，
  隔 2 秒到 20 秒问一次，多久都等，通了接着做。没用成过的（多半地址写错了）照旧重试 6 次；问得到却老是不成的见下面「服务忙」。顶上来的那个，原来那家也问不到才算断网。
  等着的样子同等额度（`quota` 的 `kind` 是 `network`）：能叫现在再试、改选别的模型，大脑没了也接得着；常驻那份见到就把大脑叫起来，不用等到几点。
  - **工具也等**（`brain::run_tool`、`tools::note_away`；以前当场算没做成，模型多半就凭记忆答了）：搜网页（几家全连不上）、看网页、连 MCP 服务、
    调 MCP 的工具没做成，这时模型也问不到（同上面那样问），就等通了再做一次。只重做不会做成两遍的：MCP 的工具要写着自己只读，或者那一下根本没发过去
    （`http::unsent`）；发过去了、没等到回话的不知道那边做了没有，照旧交给模型。本机起的 MCP 服务自己去上网，没上成只会说没做成（`isError`）：只读的也算。
    模型还问得到的（地址写错了、那个网站自己停了；模型就在这台上、在内网）照旧当场交给它看着办。
  - **命令、能力的动作不重做**（`git push`、装依赖；不知道做到了哪，重来一遍不一定没事）：结果留着，网通了才问得到模型。这时它看到的还是那时候的「连不上」，
    所以等之前补一句断过网（`edith.back-online`，`brain::offline_note`），由它看着再做。刚做完的几步里有跑命令、能力、MCP 的才补，一次断网只补一句；
    以「（系统提示）」开头，界面上不显示。
  - **答到一半断了**：出来的照收，按被长度截断的走（`continue.output` 从断点处接着写）；断在工具参数中间的那个调用丢掉、重新调，还没说出话的整段重来。
    好好关上、只是没有结束标记的也这样；从来不给结束标记的模型头一回多问一句，认出来以后不再当成断了（`MARKS`）。连着断 6 次才算没做成。
  - **断了却没人说一声**（合上盖子、换了网）：连接上开着 TCP keepalive（`src/lively.rs`，闲 30 秒起问，三次没回应就断）；隔着代理的探不出来，
    电脑睡过、醒来 20 秒还没动静的当成断了（`http::Silence`），没睡过的最多等 30 分钟。
- **服务忙**（2026-12-28，`Request::Busy`；以前重试 6 次、约 1 分钟就算这一轮没做成）：HTTP 5xx、在流里说自己出错（`brain::stumbled`：server_error、
  智谱的 500 / 1234……，忙不过来的 friday-core 认）、连得上却没答就断，照旧先重试 6 次；还不行，这个模型又答过话（`service-usage.json` 里那家的
  `models.<模型>`，记着上次答话的时间），就等它缓过来：隔 30 秒到 2 分钟发一句最短的问（`vision::awake`），答得了就接着做，多久都等；
  问了四回都没答，拿这一段真的试一次（有的服务偏不答那样的）。
  样子同断网（`quota` 的 `kind` 是 `busy`）。最短的那句答得了、这一段还是不行，三回以后算没做成（是这段请求的问题）；502、503、529 说的就是它忙，不数。
  没答过话的模型（多半名字写错了）、顶上来的（换别的）、Friday 的能力不等。答到一半才说自己忙的，同断线：从断的地方接着写。
- **记忆库**（`src/memory.rs`，同 Friday 的 MEMORY.md 精简）：`memory.json`，一条是 `{id（m + 4 位）, kind, text, project, pinned, source, state, uses, …}`。
  模型用 `save_memory` 把用户明说要记住的当场记下（`replaces` 改掉记过的那条），`search_memory` 按关键词查（这个项目的和通用的，没有再找全部项目；连着写的中文按两个字两个字对）；
  常驻的（pinned）和用户定的规矩每轮放进系统提示，主智能体、子智能体都有。规矩（`is_rule`，同 Friday v2.97）：用户自己说的（source 是 `said` / `user` / 空，
  从 Friday、别的机器搬来的照原来的算）偏好、纠正，200 字以内、带「不许」「不要」「别再」这类词，最新的 12 条，前面标【必须遵守】，搜索时分数翻倍。
  带了哪几条写在 `UserPromptSubmit` 的 `memories` 里，edith-friday 附目录时就不重复给。Friday 的 设置 › 记忆 经 edith-friday 直接改这份文件。
- **设置**：`config.json` 的 `systemPrompt` 接在 EDITH 自己的系统提示后面；`disabledTools` 里的工具不给模型、硬调也拒绝；`defaultPermissionMode`
  是 Friday 新对话的默认权限模式（edith-friday 用）。`tools.list`（协议 §4.4）给设置页看有哪些工具、技能、MCP 服务。

## 给能力开的两个口子

大脑只管干活；客户端专有的（Friday 的终端、浏览器、本地模型、定时任务、钩子、插件……）在挂上来的能力里——Friday 的在 edith-friday 常驻的那份
（[edith.tools/docs/FRIDAY.md](https://github.com/integemjack/edith.tools/blob/main/docs/FRIDAY.md)）。大脑给能力开两个口子（协议 §6.6、§6.7）：

- **模型地址**：`baseURL` 不是 http 的模型（Friday 本地模型的 `power://llm`）每段请求前问报了 `models` 的能力要真地址（它先拉起模型服务）。
- **钩子**：用工具前后、交来的话交给模型前、一轮做完时问报了 `hooks` 的能力（同 Claude Code 的钩子）：拦下、要确认、免确认、改参数、补话、不让停；
  能力也用它替自己的动作说怎么批准（浏览器按网站问、本机地址、点付款自动模式也问）。

能力的动作回的图片（`media` 里 `image/*` 的本机文件）同自带工具的截图：跟在工具结果后面交给能看图的模型。
读到的、命令写出来的、能力给的图片、声音、视频还随 `result` 事件报给界面（`media`，存档在 `x_edith_steps` 那一步里），由界面放给用户；`read_file` 读声音、视频就是放给用户，模型要知道内容用能听、能看的工具。

## 升级

起来时看一眼老的数据、配置（`src/migrate.rs`）：v0.1.9 及以前放在项目里的会话（`<目录>/.edith/sessions/*.json`）挪到
`~/.edith/projects/` 下换成 `.jsonl`，`main-session` 删掉；能力配置里经 `edith-mcp` 接的 MCP 服务（edith.tools 已经没有它了）、
更早的 `"protocol": "mcp"` 项，挪进同一层的 MCP 配置。

`edith tools update edith` 把自己换成最新的发布（integemjack/edith 的 `SHA256SUMS`，核对、试跑过才换；`EDITH_RELEASES` 换地方）。只管 `.versions` 里记了版本的，
自己编的不碰。没有界面连着的机器上由 edith-friday 常驻的那份每小时跑一次（edith.tools 的 docs/FRIDAY.md），连着的桌面端也每小时看一次。

界面连着的大脑（`edith run --linger`）自己换新版：程序文件换了、10 秒里手上没有在做的，就退出让位，界面马上接上新起的。
停在那儿等的不算在做——等批准、等回答、等密钥、等额度、等网，自己的、派出去的都一样：都记着的（见上面「大脑重启以后」），新的接着等，
界面上还是那张卡片。只要有一样真在做、或者停着的接不回来（终端里打的、Claude Code 等额度的、助手自己那一轮），就等它完。
有停着的、又没有界面连着时不换：没人起新的，额度回来、网通了就没人接着做。
退的那一刻正好答了的：不往下做，新的再问一遍（`draft::standing`）。

## 用法

把一段会话带到另一台接着聊：`edith --give <目录> <会话> | ssh <主机> edith --take <目录>`（carry.rs）。会话、附件、子 Agent 记录和项目文件一起，里面的路径换成那边的；会话只往后接，各聊各的另存一段；改一条重发之前的那几支也带，那边还停在改之前的就换成现在这支、原来的留成一支（结果里 `state: "moved"`、`branches` 是多了几支）；下面的子会话跟着带、那边也排在它下面，每段各照同样的规矩（`--list` 里 `kids: {all, fresh}`，结果里 `kids` 是带了几段；单带一段子会话时记着上级是谁，上级后来也带到了就排回去；两头都要这一版，旧的一头只带主会话）；选的模型、权限（「完全」除外）和改过哪些文件的记录也带，那边有的不动；那边改得更晚的文件不动，`--over` 才换；换掉的旧文件留一份在那边的 `~/.edith/trash`（结果里的 `replaced`、`aside`）。

```
edith "把 src 里的 TODO 列成清单"        在这个目录干一件事（新会话；能力中途补充的、排着的也干完再退出）
edith [目录]                            一句一句聊（新会话）；干活时再打字算补充；Ctrl+C 停下这一轮
edith -c "接着把第二条做了"             接着这个目录最近的会话（-r <会话 id> 接着指定的）
edith -w "…"                            开一个 git worktree 去那里干（没改东西退出时删掉）
edith worktree [list | prune | remove <编号> [--force]]   看 -w 开的 worktree、清掉没改东西的（被强行结束留下的）、删掉一个
edith run [目录]                        一直开着，只听能力的（新会话是焦点；-c / -r 同上；--idle 不新开会话；--linger <秒> 没有连接、闲这么久就退）
edith attach [目录] ["…"]               接到这个目录正在跑的大脑上（经套接字，自己当一个叫 terminal 的能力）
edith attach --stdio [目录]             给界面用：标准输入 / 输出接到大脑上，原样转发能力协议；没在跑就起一个（run --idle --linger 1800，脱离这个进程）；
                                        远程就是 ssh 主机 edith attach --stdio 目录。目录往上找 .edith/、到 git 根，和 edith-friday 用的是同一个大脑
edith sessions                          列出这个目录的会话
edith instances                         列出这台机器上在跑的大脑、它们的能力和入口地址
edith capabilities [add | remove]       管能力（默认本地那层；--project 项目那层、--global 全局那层）
edith mcp [add | add-url | remove]      管 MCP 服务（同上）
edith tools [install | update | remove | run]    共用的工具（edith.tools）
edith friday [install | uninstall | status]   装成这台的 Friday 服务端（edith-friday 网关放进 ~/.friday-server/bin，Friday 客户端连这台就是 EDITH）
```

在那台电脑前面打开的、从别处 ssh 连过去的，用的是**同一个大脑**：同一个用户、同一个数据目录（`~/.edith`）、同一个工作目录就只有一个，
谁先来谁起，后来的接上去，会话、正在说的话、等批准的事两头都看得到；都走了闲半小时才退，断了 SSH 不影响。要两头是同一个系统用户——
换了用户家目录就不是同一个，各是各的。Windows 上经 SSH 进来的程序没有桌面，在那儿起的大脑开不了窗口：这个用户在那台登录着时
（远程桌面断开着也算）就起到他的桌面里去，和坐在那里打开的一样（`src/desktop.rs`：一个用完就删的计划任务，照平常的权限，不提权；
别的程序要这样起的用 `edith --to-desktop <说明文件>`）。没人登录时在没有桌面的地方照常干活，有人登录以后一闲下来就让位，下次起到桌面里。

管道送进来的也算要做的事（`cat 报错.log | edith "看看怎么回事"`）：给了参数时最多等 1.5 秒（从脚本、定时任务、别的智能体里起的 edith，
标准输入常常是一直不关的管子），没给参数就读到底。

大脑用哪个模型：`~/.edith/config.json`（`{"baseURL", "apiKey", "model", "thinking"?, "temperature"?, "enableThinking"?, "supportsVision"?, "visionChecked"?, "extraBody"?, "contextTokens"?}`；
`supportsVision` 没确认过时在线模型先当能看，见[模型、记忆、设置](#模型记忆设置)的「能不能看图」），
环境变量 `EDITH_BASE_URL` / `EDITH_API_KEY` / `EDITH_MODEL` 盖掉同名的；几个模型、密钥库见[模型、记忆、设置](#模型记忆设置)。

全局 `~/.edith`（`EDITH_HOME` 换地方；设置里换过位置的在 `~/.edith/storage.json` 写着，正在搬时等它搬完，盘没接上时说清楚、不另建一份）：

| 文件 | 内容 |
|---|---|
| `config.json` | 模型（顶层的、`engines`、`defaultEngine`）；`searxng`（可选，搜网页用自己的 SearXNG）；`permissions`（审批：mode、allow、deny、additionalDirectories）；`systemPrompt`、`disabledTools`、`defaultPermissionMode`、`autoContinue`（做完一块、说了还能接着做哪一块的，不等用户点直接做，默认关）；`userStopsOff`（不用停下来交给用户的几类：`money`、`account`、`secret`、`authorization`、`decision`、`handsOn`、`system`，没写的都停） |
| `secrets.json` | 密钥库：`engines` 按名字引用的密钥（只有自己能读）；`secrets-meta.json` 记哪些是自动收进来的、哪些说了不是密钥 |
| `memory.json` | 记忆库 |
| `.writing` | 锁：改上面这几份和 `friday.json`、`mcp.json` 的程序（各目录的大脑、网关）读、改、写时拿着它，不互相盖掉。这几份有读不懂的（手改漏了逗号）一律不改，说出来 |
| `friday.json` | edith-friday 网关自己记的：置顶、草稿、每段会话选的档位、分出去的各支、最近一轮怎么结束的（edith.tools 的 docs/FRIDAY.md） |
| `utc-offset` | 用户那边比 UTC 快几分钟：界面握手时报的，和这台机器一样就没有这个文件（[协议 §3.1](CAPABILITY-PROTOCOL.md#31-initializeedith--能力请求)） |
| `trust.json` | 信任了哪些目录的项目 / 本地配置（按内容哈希） |
| `capabilities.json`、`mcp.json` | 全局那层的能力、MCP 服务（[协议 §8](CAPABILITY-PROTOCOL.md#8-配置capabilitiesjson)、[§9](CAPABILITY-PROTOCOL.md#9-mcp-服务)） |
| `projects/<工作目录的路径，不是字母数字的换成 ->-<路径哈希前 8 位>/` | 这个目录的数据：`sessions/<id>.jsonl` 会话（只追加，一行一条；同一个会话几个大脑接着写也不互相盖掉；记在 `#branch` 名下的是分出去的另一支）、`reads/<id>.json` 会话读过的文件（先读后改用）、`changes/<id>/` 会话改动的基线、`agents/<会话>/<id>.json` 子 Agent 的运行记录、`logs/<能力名>.log` 能力的日志 |
| `Prompts/` | 提示词（`prompts-edith.md` 是 EDITH 自己的；改了下一段请求就用新的（在跑的大脑也是），改坏的段自动用自带的；friday-core 的 prompts 管合并） |
| `instances/<目录的键>-<进程号>.json` | 在跑的大脑：目录、进程、套接字的地址和主令牌、能力、入口（[协议 §8.2](CAPABILITY-PROTOCOL.md#82-在跑的大脑instances)） |
| `instances/<目录的键>.lock`、`.only` | 起大脑时排队的锁：起它的那头拿 `.lock`，它自己登记之前拿 `.only` |
| `tools/<工具>/` | 从 edith.tools 下的工具；`tools/installed.json` 记版本 |
| `devices.json`、`devices/` | 共享设备的定义、设备服务的登记和日志（edith-connect） |

项目目录里只放**配置**：

| 文件 | 内容 |
|---|---|
| `.edith/capabilities.json`、`.mcp.json` | 项目那层（提交进仓库，大家共用） |
| `.edith/capabilities.local.json`、`.edith/mcp.local.json` | 本地那层（只给自己，不提交） |
| `.edith/worktrees/<编号>/` | `-w` 开的 git worktree |

## 原型之后

- 子智能体按活挑模型（`work`、`thinking`、`engine` 现在收下不用）、看门狗（`liveness`）、往下派的放后台（`wait_agents`）、`report_to_parent`；
- 记忆、任务状态；
- 能力层的「本事」：能力声明自己能做「听录音」「生图」这类固定的本事，大脑挑由谁来做（Friday 的 Capability / Provider 规则）；
- 桌面端（Swift / Qt）改成 EDITH 的能力；远程机器只装 EDITH。

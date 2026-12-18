# PulseDeck 卡片配置指南

编辑 `~/.config/pulsedeck/config.toml`，或在同级 `config.d/` 中创建独立模块；复制一个 `[[cards]]` 配置块并修改 `id`、
`title`、`order`、`renderer` 和数据源即可。内置渲染器包括 `value`、
`progress`、`status`、`text`、`action`；`list` 和 `composite` 只由插件卡片产出，
普通数据源卡片选择它们会显示空白（见文末「配置限制与严格字段」）。数据源包括
`builtin`、`file`、`command`、`http` 和 `text`。v4 继续使用按类型分组的紧凑数据源，
不使用通用的 `type/program/args/options` 字段袋。

当前配置接口固定为 schema v4，文件第一项必须是：

```toml
schema_version = 4
```

正常启动不会自动迁移或忽略旧接口：版本不符、未知字段、旧别名和未知枚举值都会使整份
配置加载失败；热重载失败时继续保留上一次成功加载的运行配置。启动时被拒绝的配置也
不会被默认配置或可选卡片自动写回覆盖。v3 用户应显式运行
`pulsedeck config migrate`；它会连同同级 `config.d/` 一起转换，成功后保留
`.v3.bak` 备份，转换会规范化格式且不保留注释。

## 配置目录与模块

PulseDeck 固定扫描 `~/.config/pulsedeck/config.d/`，不再提供另一套 include 列表。
目录第一层所有扩展名严格为 `.toml` 或 `.json` 的普通文件都会加载，子目录不递归；
文件名按字典序决定覆盖顺序。推荐用数字前缀表达用途，例如：

```text
config.toml
config.d/
├── 50-workstation.toml
├── 80-pet-card.toml
└── 90-scrcpy-forge.toml
```

每个模块都必须有 `schema_version = 4`，可选 `name = "workstation"` 仅用于标识。普通
模块可包含任意完整的 `[[pages]]`、`[[cards]]`、`[[actions]]`；因此导出一张卡片时，
把卡片及其引用的 action 放进同一个文件即可。复制到另一台机器后无需修改主配置。
示例见 [`config/config.d/50-custom.example.toml`](config.d/50-custom.example.toml)。

重复 ID 默认拒绝，防止多个模块静默争用同一条目。个人配置需要以默认配置为基线时，
显式设置：

```toml
schema_version = 4
name = "workstation"
replace_existing = true

[runtime]
profile = "performance"      # 兼容/诊断字段；不改变 B2 策略

[[cards]]
id = "cpu"                   # 有意替换更早文件中的 cpu
# ...完整卡片配置...
```

只有 `replace_existing = true` 的模块才能包含 `[app]`、`[ui]`、`[runtime]`；这三个段按
字段覆盖，未声明字段继续继承主配置。页面、卡片和操作仍按完整 ID 条目替换。设置页修改
会把发生变化的字段写回最后拥有该段的模块，不会把模块内容摊平到 `config.toml`。把文件改名为 `.disabled` 可临时停用；
删除、加入模块或改变页面/卡片数量后应重启应用，普通值、颜色和 action 命令/限制可热重载。任一模块
解析失败时整次重载回滚，继续使用上一次成功配置。

修改后可先运行 `pulsedeck config check`；它会校验主文件、全部启用模块、覆盖关系以及
当前二进制实际编译进来的插件选项，不启动 GTK 窗口。也可在参数中传入另一个主配置路径，
其模块目录仍按该文件同级的 `config.d/` 解析。

不想手写完整卡片时可使用生成器。不指定 `--module` 时，它会列出 `config.d` 中的已有
配置文件，并提供“新建配置文件”；也可在脚本中直接指定已有文件或新名称：

```sh
pulsedeck config add builtin load_average --id load --title "系统负载" --refresh 30s
pulsedeck config add command --id kernel --title "内核" --renderer text --refresh 1h --module 50-workstation.toml -- uname -r
pulsedeck config add file /proc/sys/kernel/hostname --id hostname --title "主机名"
pulsedeck config add http https://example.invalid/status --id service --title "服务"
pulsedeck config add text "本地仪表盘" --id note --title "说明"
```

选择已有文件时保留该文件原有的 `replace_existing` 属性；新建的个人文件会自动设置它。
所以在个人覆盖文件中重定义默认 ID 时由个人配置优先，但工具不会硬编码用户专属文件名。
`pulsedeck config format` 会整理主文件和全部模块并移除注释，适合机器生成或导出前使用。

例如，启用已内置但默认不显示的系统负载：

```toml
[[cards]]
id = "load"
title = "系统负载"
page = "monitor"
order = 100
renderer = "value"
refresh = "30s"
enabled = true
icon = "utilities-system-monitor-symbolic"

source = { builtin = "load_average" }
```

可用的隐藏原生指标：

- `load_average`：1/5/15 分钟系统负载
- `swap`：交换空间占用
- `process_count`：进程数量
- `cpu_temperature`：CPU/SoC 温度
- `filesystem`：根文件系统占用
- `network_traffic`：上下行实时速率

任意 Shell、Python、Go 或独立 Rust 程序都可通过 `command` 数据源成为卡片，
因此自定义业务逻辑也不需要重新编译 PulseDeck。配置文件保存后会被重新读取；新增或
删除卡片后重新打开应用即可重建页面。

完整可复制配置见 `config/config.example.toml`；`config.example.json` 使用相同的
当前 schema。每个 `id` 应在自己的类型中保持唯一，卡片引用的 `page` 必须存在。

## 通用卡片字段

```toml
[[cards]]
id = "unique-id"              # 必填，稳定且唯一
title = "标题"                 # 必填
page = "monitor"              # 必填，对应 [[pages]].id
order = 10                    # 数值越小越靠前
renderer = "value"            # value/progress/status/text/list/composite/action
refresh = "30s"               # 支持 5s、2m、1h、1d
enabled = true
icon = "computer-symbolic"    # 可选，Freedesktop 图标名
description = "说明"           # 可选
cache_ttl = "5m"                # 可选
click_action = "action-id"     # 可选，点击整张卡片时执行对应 [[actions]]
# schedule = "daily@08:00,20:00"
```

`refresh` 必须带 `s`、`m`、`h` 或 `d` 单位。设置 `schedule` 后，应用按每日固定时间生成独立
缓存周期。失败任务会进行有上限的退避，避免持续快速重试。

调度器保留每张卡的原始间隔，再按统一策略快照中的工作级别计算实际间隔。映射且处于白天时，
默认 `Full` 使用原始间隔，不受焦点、非活动宽限或本地空闲影响；`Reduced`／`Minimal` 只由
电池安全或真实热压力等策略上限触发；`Suspended`（应用未映射）是硬停止。显式单卡
`inactive_behavior`／`idle_behavior` 仍是用户主动覆盖。文件和网络状态可由事件唤醒，并保留
有界 watchdog；后台收到的手动／事件请求会排队，在允许时执行。临近任务会合并唤醒，但不会
提前执行固定时间计划。

可用 `[cards.runtime]` 覆盖自动分类：

```toml
[cards.runtime]
workload = "expensive"          # auto | live | normal | expensive | event
inactive_behavior = "inherit"   # inherit | keep | throttle | pause
idle_behavior = "pause"         # inherit | keep | throttle | pause
inactive_interval_seconds = 120  # 可选；throttle 时使用，且不会快于 refresh
idle_interval_seconds = 300      # 可选
minimum_interval_seconds = 5
```

`auto` 将 command／HTTP 识别为 `expensive`，file／text／电池容量和温度／CPU 温度／内置网络状态识别为 `event`，
内置网络吞吐识别为 `live`，有状态功耗和其他内置指标识别为 `normal`。继承的高成本任务白天至少间隔 30 分钟；
把确实便宜的命令或 HTTP 卡显式标为 `normal`／`live` 可退出该下限。`keep` 保持原始间隔；
`throttle` 使用显式间隔或内置倍率；`pause` 停止周期刷新；`inherit` 使用工作量默认值。
外接电源行为属于全局 `external_boost`；B2 映射白天已是 `Full`，它不会越过电池/温度安全上限，也不提供单卡外接电源倍率。

`click_action` 只引用已有 `[[actions]].id`，不会在卡片中重复保存命令。是否显示
二次确认由对应 action 的 `confirm` 控制；设置 `visible = false` 可只保留点击入口，
不在操作页渲染重复按钮。卡片内的刷新按钮仍只刷新数据，不触发 action。使用
`renderer = "action"` 时，其“执行”按钮触发同一个 `click_action`；执行期间显示 spinner
并禁用按钮，结果返回后恢复。未配置有效 `click_action` 时按钮保持禁用。

`Number` 和 `Percentage` 主数值由所有相关渲染器共享同一格式化规则：整数百分比不保留
无意义的 `.0`，温度和中文量词直接紧跟数值，`W`、`GiB` 等拉丁单位保留空格，非有限
数值显示为 `—`。网络卡以 IP 为主值，连接状态和连接名称放在下方；无法取得 IP 时回退
显示“已连接/受限/未连接”等状态。IP 使用普通前景色；电池容量达到 80% 时主值显示
绿色，降到 20% 时显示红色，中间电量使用普通前景色；
功耗卡在充放电时显示电池功率，下方显示预计剩余或充满时间。
电池已充满或未充电时，若检测到外接供电，卡片优先显示电源接口测得的输入功率。
接口缺少读数时，支持的 AMD APU 可通过 `amdgpu` 提供芯片功耗，副标题标为「APU 功耗」。
该读数包含 CPU 和核显，不含屏幕等其他负载。两者均无读数时显示「不可用」。

需要确认时可使用 `confirm_title` 和 `confirm_detail` 自定义确认页内容。省略后会使用
action 名称作为标题、action 描述作为说明，因此确认页仍会指出即将执行的操作。

### 卡片点击动作完整实例

把「点击卡片」和「执行命令」组合起来的可复制配置：状态卡展示服务运行状态，点击卡片
经确认后切换启停；action 设置 `visible = false` 时不占用操作页空间：

```toml
[[cards]]
id = "service-status"
title = "服务状态"
page = "monitor"
order = 90
renderer = "status"
refresh = "5s"
icon = "system-run-symbolic"
description = "点击卡片切换服务"
click_action = "toggle-service"

source = { command = { run = ["sh", "-c", "if pgrep -f '[m]yservice' >/dev/null 2>&1; then echo '● 运行中'; else echo '○ 已停止'; fi"], timeout = "5s" } }

[[actions]]
id = "toggle-service"
name = "切换服务"
description = "根据当前状态启动或停止服务"
icon = "system-run-symbolic"
page = "actions"
visible = false
timeout = 30
confirm = true
confirm_title = "切换服务？"
confirm_detail = "运行中则停止，未运行则启动。"
command = ["sh", "-c", "if pgrep -f '[m]yservice' >/dev/null 2>&1; then pkill -f '[m]yservice'; echo 已停止; else setsid nohup myservice >>\"$HOME/.local/state/myservice.log\" 2>&1 </dev/null & sleep 1; echo 已启动; fi"]
```

要点：

- 命令源直接执行 `run` 数组的第一项，不经 shell；轻量场景可用 `sh -c` 包一层，复杂逻辑推荐
  写成独立脚本并把路径作为第一项（见「命令」）。
- `pgrep -f` 会匹配完整命令行，用 `[m]yservice` 字符类写法可避免匹配到执行检测的
  `sh -c` 自身，否则状态会恒为“运行中”、停止时还会误杀自己。
- 后台启动的进程务必 `</dev/null` 并把 stdout/stderr 重定向到日志文件，否则会占住
action 的输出管道，导致结果对话框迟迟不返回。
- `renderer = "action"` 的卡片会显示一个“执行”按钮，触发同一个 `click_action`；
  执行期间按钮禁用并显示 spinner，未配置有效 `click_action` 时按钮保持禁用。

## 页面

页面是卡片与操作的分组容器，顶栏按 `order` 排序展示。默认内置 monitor/actions/settings
三个页面（配置缺省时自动兜底），新增页面只需追加 `[[pages]]` 块，卡片用 `page` 引用：

```toml
[[pages]]
id = "tools"
title = "工具"
icon = "utilities-system-monitor-symbolic"  # 可选，顶栏图标
order = 25

[[cards]]
id = "my-card"
title = "我的卡片"
page = "tools"      # 引用上面的页面 id
order = 10
renderer = "value"
refresh = "30s"
icon = "computer-symbolic"
```

页面 `kind` 字段可挂载编译期插件页面（如 `kind = "scrcpy-forge"`），插件页面由
`[pages.plugin]` 提供专属配置，不参与通用卡片系统，见「可选 ScrcpyForge 页面」。

## 数据源示例

`source` 是单一类型映射，不能同时声明两种数据源。简单源保持一行即可；HTTP 解析器等
复杂结构也仍位于对应类型内部。

### 内置指标

内置指标不启动外部进程，适合系统监控：

```toml
source = { builtin = "filesystem" }
```

全部名称：`cpu`、`memory`、`uptime`、`battery_capacity`、
`battery_temperature`、`power`、`network`、`load_average`、`swap`、
`process_count`、`cpu_temperature`、`filesystem`、`network_traffic`。
没有电池或温度传感器的设备会显示不可用，不需要按机型修改配置。

### 文件

```toml
source = { file = { path = "/proc/sys/kernel/hostname" } }
# 需要完整文件时：source = { file = { path = "/path", first_line = false } }
```

文件源适合 procfs、sysfs 或普通文本。路径属于运行设备的本地配置；公开示例不要写入
个人主目录。文件卡首次读取后由目录文件监视器触发更新，不再周期唤醒；手动刷新仍然
可用。

### 命令

```toml
source = { command = { run = ["uname", "-r"], timeout = "5s", max_output = 4096, subtitle_lines = 3 } }
```

`run` 的数组成员直接传给子进程，不经过 shell；`reverse_lines = true` 可反转多行输出。
需要管道、重定向或变量展开时，应在自己的本地脚本中实现，并将脚本路径作为第一项；
不要把未经信任的内容拼入命令。
命令失败时，卡片只显示 stderr 最后一个非空行（例如 Python traceback 最后的
`RuntimeError` 消息），完整 stderr 保留在 tooltip 中，因此离线错误不会撑高卡片。

### HTTP

```toml
[cards.source.http]
url = "https://example.invalid/api/status"
method = "GET"
timeout = "10s"
max_output = 65536
headers = { Accept = "application/json" }

[cards.source.http.parser]
type = "json_path"
path = "data.status"
```

POST/PUT 等请求可用 `body` 提供请求体。HTTP 方法支持 `GET`、`POST`、`PUT`、`DELETE`
和 `PATCH`。真实服务地址、认证请求头
和 token 只应写入被 Git 忽略的本地配置，不要提交到公开仓库。
HTTP、command 和 file 数据源实例会长期复用；正则解析器只编译一次。

### 静态值

```toml
source = { text = "本地仪表盘" }
```

静态值适合说明、分组提示或暂不需要轮询的数据。
它只在首次加载或配置重建时求值，不进入周期调度。

## HTTP 解析器

- `json_path`：用点号访问对象或数组，如 `data.items.0.value`；数值文本加
  `as_percentage = true` 可转为百分比。
- `regex`：使用 `pattern` 和可选的 `capture`（捕获组索引，默认 1）提取文本。
- `number`：使用 `multiplier`、`divisor`、`decimal_places` 和 `suffix` 转为数值。
- `first_line`：只保留第一行，并可追加 `suffix`。

正则提取实例（从 `Load: 0.5` 中提取数字）：

```toml
[cards.source.http.parser]
type = "regex"
pattern = "Load: ([0-9.]+)"
capture = 1
```

数值解析示例：

```toml
[cards.source.http.parser]
type = "number"
divisor = 1000
decimal_places = 1
suffix = "°C"
```

## 操作按钮

操作仅在用户点击时运行，不是周期卡片：

```toml
[[actions]]
id = "system-summary"
name = "查看系统信息"
description = "显示当前系统内核和架构"
icon = "utilities-system-monitor-symbolic"
page = "actions"
command = ["uname", "-a"]
timeout = 5
confirm = false
max_output_bytes = 4096
```

会修改系统状态的操作应设置 `confirm = true`。PulseDeck 不会自动提权；若本地操作
需要管理员权限，应由用户明确配置 `pkexec` 等授权工具。

`[[actions]]` 可用字段：`id`、`name` 必填；`description`、`icon` 可选；`page` 指定
渲染页面；`visible = false` 时不渲染按钮，仅作为卡片 `click_action` 的隐藏入口；
`command` 为 `["程序", "参数", ...]`；`timeout` 默认 10 秒；`confirm = true` 时点击
先弹确认框，可用 `confirm_title`/`confirm_detail` 自定义文案（省略则用 name/description）；
`max_output_bytes` 可单独覆盖全局输出上限。

## 卡片尺寸

默认普通模式使用三列、紧凑模式使用六列，两种模式都会根据页面当前可见高度计算
三行卡片高度，因此分别可让 3×3 或 6×3 张卡片刚好填满可见区域。`card_height`
是最小高度：窗口较高时卡片自动增高，窗口过小时则保持下限并允许页面滚动。
较长内容会自动切换为较小字号，不再把整行卡片撑高：

```toml
[ui]
card_columns = 3
card_height = 133 # 自适应高度的下限
fixed_card_size = true
# card_width = 180 # 省略时自动等分可用宽度
```

单张卡片可以在 `[cards.display]` 中覆盖全局设置：

```toml
[cards.display]
card_width = 220
card_height = 160
fixed_size = false # false 表示内容较多时允许卡片继续增高
minimum_change = 5.0   # 主数值变化低于该阈值时不重绘（省电、防闪烁）
columns_after = 5      # value 渲染器 + 多行文本时：超过 5 行切换多列
columns = 2            # 多列模式列数，默认 2
```

`columns_after`/`columns` 只对 `renderer = "value"` 且命令输出多行文本生效——这是
普通数据源唯一能做出“列表”效果的方式（`list` 渲染器本身仅插件可用）。

单卡片尺寸覆盖仍是下限；例如 `card_height = 160` 会阻止该卡片缩到 160 像素以下，
但不会阻止页面在空间充足时把三行统一增高。

## 静态 SVG 装饰

普通卡片可以同时使用一张底层背景 SVG 和一张右上角前景 Logo。二者都是静态本地资源，
不会增加轮询、动画帧或后台任务。前景 Logo 使用覆盖式布局，不参与标题栏宽度测量，因此
不会改变标题的几何居中位置，也不会让原有控件为它重新排版。配置 Logo 后，它会直接
在常规模式替代默认刷新图标并保留点击刷新行为；紧凑模式不提供单卡刷新，但仍显示 Logo。

```toml
[cards.display.logo_svg]
path = "artwork/power-logo.svg"
size = 24                       # 8–64 逻辑像素，默认 24
opacity = 0.9                   # 0.0–1.0，默认 0.9

[cards.display.background_svg]
path = "artwork/power-background.svg"
opacity = 0.1                   # 0.0–1.0，默认 0.1
fit = "contain"                # contain / cover
position = "right"             # 见下方可选值
```

相对路径统一从 PulseDeck 配置目录（通常是 `~/.config/pulsedeck/`）解析，绝对路径也可用。
只接受存在的普通 `.svg` 文件；路径、透明度、Logo 尺寸或枚举值不合法时，整次配置重载会
被拒绝并继续使用上一份有效配置。`background_svg.position` 可取 `center`、`left`、
`right`、`top`、`bottom`、`top-left`、`top-right`、`bottom-left`、`bottom-right`。

背景 SVG 位于文字和控件之下，并会与 `[cards.display.colors].background` 以及各状态的
渐变背景合成为独立图层；状态只改文字颜色时不会重置 SVG。Logo 位于标题栏最上层并作为
常规模式下该卡片的刷新按钮；点击它只刷新数据，不触发卡片的 `click_action`。紧凑模式
中的 Logo 是不可点击的装饰层。建议背景素材保留透明区域并使用较低透明度，Logo 则保持
小尺寸，以延续信息优先、低干扰的卡片风格。

配置监视器只监视主配置和 `config.d` 模块，不监视 SVG 内容。替换同一路径下的素材后，
需要触发一次配置重载或重启应用；仅修改规则、路径或显示参数仍可随配置热重载生效。

## 普通卡片的状态与颜色

普通非插件卡片可以把采集结果映射为命名视觉状态。状态规则按配置顺序求值，**首条匹配
规则生效**；没有规则匹配时保留现有渲染器、主题颜色和数据源状态行为。规则只在已有的
数据更新中求值，不增加轮询、动画帧或后台工作。

以下温度卡展示数值范围、状态文案、图标、多色背景和颜色过渡的完整组合：

```toml
[cards.display.transition]
duration_ms = 220             # 0 表示关闭；最大按 5000 ms 处理
easing = "ease-out"           # linear/ease/ease-in/ease-out/ease-in-out

[[cards.display.states]]
name = "comfortable"
max = 39.9                    # min/max 均为闭区间

[cards.display.states.colors]
accent = "#33d17a"
value = "#33d17a"

[[cards.display.states]]
name = "warm"
min = 40.0
max = 44.9

[cards.display.states.colors]
accent = "#e5a50a"
value = "#e5a50a"
background = ["#e5a50a", "#ffbe6f"]

[[cards.display.states]]
name = "hot"
min = 45.0
label = "温度过高"             # 状态期间替换主显示文案
icon = "dialog-warning-symbolic"

[cards.display.states.colors]
accent = "#e01b24"
value = "#e01b24"
background = ["#e01b24", "#9141ac"]
background_opacity = 0.16
```

每条 `[[cards.display.states]]` 支持以下匹配字段：

- `source_state`：数据源生命周期，取值为 `normal`、`loading`、`unavailable`、`error`
  或 `cached`。它可以让加载、失败、不可用和缓存状态也拥有专属文案与配色。
- `min` / `max`：主值的闭区间边界，适用于 `Number`、`Percentage`，也适用于内容可直接
  解析为数字或百分比的文本。
- `equals` / `contains` / `regex`：匹配主文本；`ignore_case = true` 同时作用于三者。
  正则只在加载配置时编译一次；无效正则不会匹配。
- `status_level`：匹配 `status` 值的 `good`、`normal`、`warning`、`critical`、`error`
  或 `unknown` 语义级别。

同一规则中填写的条件使用“并且”关系；例如 `source_state = "normal"` 加
`contains = "运行"` 要求两者同时成立。完全不写匹配字段的规则是兜底规则，应放在列表
末尾。`name` 用于标识状态，同一张卡片内应保持唯一。`label` 与 `icon` 是可选展示覆盖；
离开该状态后会自动恢复数据值和卡片原图标。

基础颜色放在 `[cards.display.colors]`，状态颜色放在对应的
`[cards.display.states.colors]`。状态层只覆盖自己声明的区域，其余区域继续继承基础颜色
或主题默认值：

```toml
[cards.display.colors]
accent = "#3584e4"            # 左侧强调边
value = "#f6f5f4"             # 主值及加载/错误提示
title = "#ffffff"
icon = "#99c1f1"
subtitle = "#deddda"          # 顶部静态说明
footer = "#c0bfbc"            # 底部动态说明/缓存标记
progress = "#62a0ea"          # progress 渲染器的填充块
background = ["#3584e4", "#9141ac", "#2190a0"]
background_opacity = 0.12      # 0.0–1.0，默认 0.12
```

颜色只接受 `#RGB`、`#RGBA`、`#RRGGBB` 或 `#RRGGBBAA`，无效值会被忽略，避免把配置
内容注入 GTK CSS。一个 `background` 颜色生成纯色淡化背景，两个或更多颜色生成从左上
到右下的渐变；建议保持默认低透明度，以延续 PulseDeck 克制、信息优先的视觉风格。
没有任何颜色配置时，CPU、内存、电池等原有自动强调色和 status/progress 语义色完全
不变。自定义 `value` 后会有意覆盖渲染器的默认语义色；需要按状态变化时应把它放到各
状态的 `colors` 中。

状态切换通过 GTK CSS 完成，只对颜色、背景色和边框色做过渡，不启动逐帧动画。
`reload_on_change = true` 时，修改规则、颜色、文案或过渡会清除上次显示结果并立即请求
一次刷新，因此无需重启；新增、删除卡片或改变页面层级仍需重新打开应用。

这些字段只属于普通卡片。带 `kind` 的 PetCard 等插件卡片继续使用各插件自己的视觉与
状态配置，不会被通用状态规则改写。

页面切换栏右上角的网格按钮可在默认列数和六列紧凑布局间切换。紧凑模式仍保留标题、
主要数值、顶部说明和底部状态文字，并隐藏普通图标与默认刷新图标；配置了 `logo_svg`
的卡片会继续显示不可点击的装饰 Logo。选择通过
`${XDG_STATE_HOME:-$HOME/.local/state}/pulsedeck/compact-grid` 原子保存，下次启动
及配置热重载后继续使用上次模式。

设置页最多使用 `[ui].card_columns` 指定的列数，并限制为三列；竖屏宽度不足时自动
降为两列或一列，避免设置控件的最小宽度撑大整个页面和顶栏。

## 固定时间更新

命令、HTTP 和外部插件卡片都可以声明每日更新时间。应用会为每个时间点生成
独立缓存周期，同一周期最多执行一次；如果应用在时间点之后才启动，会补取当天
最近一期，而不会要求应用恰好在该分钟运行：

```toml
schedule = "daily@08:05,12:05,16:05,20:05"
cache_ttl = "4h"
```

该机制不依赖卡片 ID、标题或脚本内容，任意定时联网或命令卡片都可直接复用。
`schedule` 目前仅支持 `daily@HH:MM,HH:MM` 这一种格式（多时间点用逗号分隔），
不支持 cron 表达式。
持久缓存前有进程内缓存；相同结果至少间隔一段时间才重写磁盘，新的计划周期或变化的
结果仍会原子写入，避免每次成功刷新都产生写放大。

## 运行与省电

全局 `[runtime]` 的推荐默认值见 `config.example.toml`。`profile` 可选
`performance`、`balanced`（默认）或 `eco`，仅保留为兼容/诊断字段，不是设置页控制；映射白天的默认监控均为 `Full`；焦点、
`inactive_grace_seconds` 和本地空闲只保留诊断/界面含义。未映射才进入 `Suspended`。

`screen_inhibit` 可选 `never`、`while-active`（默认）或 `while-mapped`，只请求抑制
空闲熄屏；`suspend_inhibit` 可选 `never`（默认）、`while-active` 或 `while-mapped`，用于独立请求
阻止系统自动休眠/挂起，并且与刷新、Agent、供电及空闲视觉独立。挂起抑制会增加耗电，窗口取消映射或应用退出时释放。`idle_view` 可选
`none`（默认）、`dim` 或 `minimal`；后两者只改变应用内显示，不修改系统亮度。
真实点击、触摸、滚动、键盘、拖动、页面切换、手动刷新和插件控制会重置空闲时间并续期
`observation_lease_seconds`；自动刷新、网络请求、动画、Agent hook 及状态文件变化不会。
租约默认 300 秒，仍受五分钟硬上限约束。

夜间静默按本地时钟使用半开区间 `[start,end)`，不依赖用户是否空闲；起止小时相同则禁用。
静默暂停普通周期本地/远程工作，但电源、电池、温度、网络、Agent 信号和手动/事件一次性
请求仍可用。真实输入会在租约期限内恢复到期的监视工作；只有真实输入能续期，后台事件不会：

```toml
quiet_hours_enabled = true
quiet_hours_start_hour = 0
quiet_hours_end_hour = 8
```

外接电源不会清除电池安全阶段或提升映射白天已为 `Full` 的工作；`external_boost` 默认关闭，
仅保留为严格 v4 兼容/诊断字段，不是设置页控制。电池安全滞回默认 Low 进入/退出 20/25%，Critical 进入/退出
10/15%；Low 将普通工作限制为 `Reduced`，Critical 限制为 `Minimal`。温热只记录诊断，
Hot/Throttled 才限制工作并冻结 PetCard；供电与温度分别采样，供电信号回退周期为有界的
15–300 秒。

手动刷新单张卡片后，刷新按钮会暂时禁用，结果返回后自动恢复；旧值在刷新期间保持可见。
只有成功的非缓存结果会替换 last-good 缓存；Loading、Unavailable、Error 不覆盖它，失败时
可继续显示带 stale 标记的上次成功值。等价结果不会触发 GTK 更新或刷新磁盘缓存年龄。

网络连接状态通过共享的 NetworkManager 快照、信号和有界 watchdog 更新，不再为每张卡重复
打开阻塞查询。CPU/内存/Swap 等相邻采集会复用短时 `/proc` 快照；CPU、网络吞吐和功率平均
仍保留数学上需要的采样间隔与窗口。配置中的 `minimum_change` 先比较稳定的主数值，动态
subtitle/tooltip 变化会按等价语义决定是否重绘。电池 sysfs 中带符号的 `power_now`、
`power_avg` 和 `current_now` 会按绝对功率读取，充放电方向仍以电池 `status` 为准。
文件/网络/供电/Agent 边沿按来源与任务合并；运行中新增边沿最多产生一次最新修订的 follow-up。
静默退出或成功重载不会把固定计划全部提前到 now，远程/高开销启动至少按 500ms 槽位分散。
动作完成（成功或失败）会按 `click_action` 反向失效所有关联启用卡片，隐藏入口也不例外。

## 可选 ScrcpyForge 页面

编译 `scrcpy-forge` feature 后会在缺少同名页面时自动创建
`config.d/90-scrcpy-forge.toml`，未编译该 feature 时不会复制插件配置；已有同 ID 页面
保持不变。示例模块仅用于覆盖服务地址、尺寸或端点等默认值。

该页面不属于通用卡片系统，默认不会编译。使用
`cargo build --release --features scrcpy-forge` 启用，独立配置模块见
`src/plugins/scrcpy_forge/config.example.toml`。页面不可见或工作级别为 `Suspended` 时
停止预览和健康请求，重新进入后自动恢复；`Reduced` 降低频率，`Minimal` 仅更新设备
元数据而不下载预览 PNG。服务端支持 ETag 时未变化图片不传输，客户端内容哈希未变化时跳过解码和纹理重建。实时预览在 Reduced 档转为低频快照，滚动出可见范围时释放预览资源。后端使用物理设备身份合并多个 ADB 连接。远程 API 需 HTTPS 和环境变量提供的认证令牌。每台已确认可用的设备拥有对应的预览卡和脚本卡；其他 ADB 连接仅在主卡中汇总提示。温热只显示诊断；
`hot`／`throttled` 状态才会降低通用工作级别，PetCard 动画冻结在当前帧并移除定时器。

## 可选 PetCard

PetCard 默认不编译。使用 `cargo build --release --features pet-card` 启用；编译进该
feature 后会在缺少同名卡片时创建 `config.d/80-pet-card.toml`，未编译时不会复制。
默认回退无需额外配置。自定义帧配置、
Codex hook、四格/六格/全屏尺寸、离线回落和完成提示音见
[`docs/PET_CARD.md`](../docs/PET_CARD.md)。

## 配置限制与严格字段

schema v4 使用严格字段解析。以下限制会直接影响配置是否可被加载：

- `renderer = "list"` / `"composite"`：普通数据源（builtin/command/file/http/text）
  无法产出列表或组合值，选择后卡片显示空白；仅插件卡片内部使用。
- 数据源只有 `builtin`、`file`、`command`、`http`、`text`；旧的 `static`
  别名会被拒绝。
- 不存在 `source.shell` 字段；需要 shell 语义时在 `run` 中明确写
  `["sh", "-c", "..."]`，或把本地脚本路径作为 `run` 第一项。
- HTTP 解析器只有 `json_path`、`regex`、`number`、`first_line`；不存在
  `parser.steps`、`template` 或 `divide` 接口。
- `[cards.runtime].workload` 只接受 `auto`、`live`、`normal`、`expensive`、`event`；
  v3 的 `class`、倍率和单卡外接电源字段会被拒绝。
- `schedule`：仅支持 `daily@HH:MM,HH:MM` 一种格式，没有 cron。
- 页面与卡片的 `id` 各自类型内唯一；卡片引用的 `page` 必须存在。

# 逆向笔记

2026-12-17 单次授权 Web Add 观测。主表点击一次保存后出现审批人指派窗口，此时独立查号未命中。精确选定授权人员后仅确认一次同流程弹窗的保存按钮，未回主表重发，未执行审批。弹窗确认后 HTTP 200 返回非 JSON `ajaxscript`，未观察到 HTTP 重定向。所检查的 `ord/id` 数字字面量均非正，页面进入合同列表，未证实直接响应有可绑定的正整数主键。未留原文，不能排除嵌套字段或其他字符串标识。独立查回的列表 `ord` 与查看页根 `ord` 均为数字且相符，不能据此补造直接回执。查看页 `Company` 为字符串，`addresslist` 为空数组，`SpStatus/CurSp` 可核对。明细 `4023` 为非空字符串，`4093/4103/4091/4955/4962` 均为字符串零。新增阶段未验证 OpenAPI 明细等价、锁释放或外部通知。后续单独授权审批通过，详情与策略见[审批前后核对](SHIPPING-ADDRESSES.md#单张授权合同的证据采集顺序)。

2026-12-17 正常收货信息管理页检索两条授权合成样本，逐条唯一命中。页面向 `/SYSN/uview/stock/Pages/Logistics/ReceiveGoodsList.ashx?jax=zb` 发送 POST。`__Command` 为空，`__SearchDatas` 数组按 `n/v` 承载 `Company` 页面上下文和 `Receiver/Mobile/Phone/Address`，本次填前两个可见条件。分页字段 `__ListViewPageInfo`，回调 `page` 中 `pageindex/pagesize/pagecount/recordcount` 为 1/10/1/1。列表 `keyfield=Id`，响应 `headers[].dbname` 为小写 `id`。`id/Company/AreaId` 为数字，`Customer` 非空字符串，`Supplier` 为空字符串，`Receiver/Mobile/Phone/Address/Zip` 均为字符串。未见独立地区层级、详细地址列或同源查看链接。管理页使用 `__msgid`，尚未验证独立构造请求的完整上下文，不复用选择页表单。

2026-12-17 管理页 `ReceiveGoodsList.ashx` 正常检索后的模型中，两条虚构样本 `id`、`Company`、`AreaId` 和四项文本相符。`Address` 与选择页 `AllAddress` 均以选择页 `address` 结尾，地区前缀不同。管理页请求映射和地区层级未证，禁止按后缀放行。

2026-12-17 双客独立网页与本机只读候选均得到 2/0，首客逐键五项相符。选择页无客户归属列，物流设置的关联客户列尚无地址键同源证据。详见 [双客核验与单张合同验收](SHIPPING-ADDRESSES.md)。

受限候选离线空页夹具要求完整表头、空 `rows` 和零记录、零页数，允许此时页码及页大小为零。默认仅核对两客列表。显式回环详情还要求根 `ord`，该字段与锁释放均未做现场验证。

仅在隔离模拟器中，详情与 Web `savetimestamp` 同版。保存持锁复查客户、审批、合同版本、来源五项及版本、空址后写入一次性提交版本。回读须命中该版本。真实上游未证实此能力，不开放写入。

离线回归（2026-12-17）验证合同新增成功正文也可含 `token expired`，不能据此重发。原生详情先逐层排除重复键，再用任意精度 JSON 数字核对。合成上游在保存时为详情分配正整数地址行键，Web 快照的空引用哨兵不作为详情主键。以上均未访问现场。

记录"智邦 ERP 没有公开接口、但我们确实需要"的那部分：**怎么发现、怎么验证、字段怎么映射、哪里容易踩坑**。

> 约定：本文件只写结论和可复现步骤，不写任何真实账号口令。所有示例账号都用占位符。

### 明细单次提交的隔离证据

旧版 `054d2c09` 用原 URL 的哈希创建 `.claim`，可能在修改页校验失败后只有占键和锁文件。离线真实旧二进制以尾 `/.` 的来源、无目标行的合同生成此格式，再升级新版：原地址与 `/./.` 的跨单同键及新键均在出站前 409，零保存。新版占键使用 `claim-v2`；首次兼容检查不能归属的旧占键持久阻断新提交，已校验历史仍可本地查询。新版本校验失败仅保留自己的版本化占键，不阻断无关新键。此验证不涉及正式实例。

`detail-submission/v1` 仅在回环验证。每个模拟来源对应一个 `loopback` 账套。跨进程先锁合同并在打开修改页前排他创建请求键文件，发送前将状态写入临时文件、同步、原子替换并同步目录。模拟明细、旧明细和设址共用合同锁，未决时拒绝新写。单发使用原有明细校验及建表，模拟上游只接受明确成功正文后再以独立详情核对。仅模拟上游按合同分别计收件与落地，Bridge 不推断落地次数。此机制依赖同机共享可靠文件锁与持久目录，不覆盖其他客户端或人工写入。真实上游的编辑锁、释放及原子版本条件仍未证实。

## 0. 适用实例

| 项 | 值 |
| --- | --- |
| 地址 | `http://192.168.2.49:2022`（示例；其他实例把主机端口替换即可） |
| 服务 | Microsoft-IIS/10.0 + ASP.NET（ASP + ashx 混合） |
| 版本 | 登录页脚本带 `?ver=32.19.20261026.173608` |
| 时区 | 服务器时间 = 北京时间（+08:00），有效期、创建时间都是本地时间字符串 |
| 字符集 | 页面 UTF-8；登录参数用 JS `escape`（`\uXXXX` 形式） |

升级后请重新验证：登录协议、方案详情页结构、移动端响应结构三处（见文末清单）。

## 1. 智邦的三种"身份"

同一台 ERP 上有三套互不相通的鉴权，混淆它们是最大的坑。

| 身份 | 取得方式 | 用在哪 | 特征 |
| --- | --- | --- | --- |
| **Web Cookie** | 登录页两步 POST，得到 `ZBCCSN` | 逆向页面（价格方案、产品档案等 `SYSN/SYSA` 页面） | 绑浏览器外壳，裸导航可能被踢回登录页 |
| **OpenAPI Token** | `POST /webapi/v3/ov1/login`，取 `header.session` | `/webapi/v3/*` 接口，放在 **`ZBAPI-Token` 请求头** | 224 位字符串（2026-12-04 实测，旧文档记 48 位），不需要验证码；`serialnum` 建议每次随机（见 §5） |
| **移动端 session** | 就是上面那个 OpenAPI Token | `/sysa/mobilephone/*`，放在 **请求体 `session` 字段** | 同一个值，换个位置用 |

关键结论：

- OpenAPI Token **不能**当 Web Cookie 用（`checkin2.asp` 会返回 `{result:41,message:"sign参数无效"}`）；
- Web Cookie 也**不能**当 OpenAPI Token 用；
- 但 OpenAPI Token 可以在移动端请求体里用——所以网关只需要维护两份凭据，不需要模拟浏览器。

## 2. Web 登录协议

### 2.1 两步

```
① POST {base}/sysn/view/init/login.ashx?jax=zb
   Content-Type: application/x-www-form-urlencoded
   body: __zbservices_endata=<编码串>
   → {"result":0,"message":"<48 位 sign>"}

② POST {base}/SYSA/checkin2.asp?dvn=<13 位毫秒时间戳>
   Content-Type: application/x-www-form-urlencoded
   body: sign=<上一步的 sign>&loginUrl=<urlencoded 登录页地址>&systemType=1&__ajaxsign=1
   → {"result":0,"message":"SYSA端登录成功"}
   响应头 Set-Cookie: ZBCCSN=...（可能还有 ASP.NET_SessionId）
```

- **不需要**先 GET 登录页预热 Cookie，裸 POST 两次即可；
- 成功后把 `Set-Cookie` 里的 `name=value` 用 `; ` 拼起来就是后续请求的 `Cookie` 头；
- `loginUrl` 必须是登录页地址且 `:` 被编码成 `%3A`（智邦前端就是这么发的）。

### 2.2 `__zbservices_endata` 编码

来自登录页引用的 `comm.js` 的 `app.ajax.encodeProc`，**不加密**，只是混淆：

```text
enc_value(v):
    b = base64(utf8(v))                  # 标准 base64，带 = 填充
    b = swap_adjacent(b)                 # s[0]<->s[1], s[2]<->s[3], ... 末尾落单不动
    b = b.replace("==", "mss2gdhb", 1)   # 只替换第一处
    b = b.replace("=",  "mssgdhb",  1)   # 只替换第一处
    return rand_digit() + rand_digit() + "2TebEh4m6d7g9z" + b

enc_body(pairs):
    return pairs.map((k,v) => enc_value(k) + "\x02" + enc_value(v)).join("\x01")

body: __zbservices_endata = urlencode(enc_body(pairs))
```

盐值固定为 `2TebEh4m6d7g9z`，前两位是随机数字（每次请求不同，服务端不校验）。

**顺序不能错**：必须"先换位、再替换填充"。反过来写，服务端不报错，直接返回 4KB 登录页 HTML，
看起来像"账号密码错误"，极难排查。

### 2.3 参数表

顺序无关，但字段必须齐（缺字段可能被当成旧版客户端）：

| key | 值 | 说明 |
| --- | --- | --- |
| `usname` | JS escape 后的账号，如 `%u9093%u4F0A%u534E` | 中文必须 escape |
| `password` | 明文 | 编码层不做加密 |
| `remberus` | `1` | 记住账号 |
| `remberps` | 空 | 记住密码 |
| `yzmcode` | 空 | 验证码；实例关闭验证码时留空即可 |
| `subsystemkey` | 空 | |
| `subsystemuid` | `-1` | |
| `jmgpwd` / `jmgguid` / `jmgmiyao` | 空 | 加密狗相关 |
| `MACAddr` | 空 | |
| `mobileloginkey` | 空 | |
| `clientrndsign` | 16 位随机数字 | |
| `loginUrl` | 登录页地址，`:` → `%3A` | |
| `loginway` | `1` | |
| `LangIndex` | `zh_cn` | |
| `__msgid` | `DoLogin` | |
| `__syscurr_cmd_text` | `%u767B%20%20%u5F55`（"登  录"） | |
| `__ajaxsign` | `1` | |

### 2.4 失败怎么判断

- 响应首字符不是 `{`（通常是 `<`，返回登录页 HTML）→ **编码写错了**，不是账号问题；
- `{"result":0,...}` → 成功；
- `result` 非 0 → 账号/密码/验证码/锁定问题，看 `message`。

登录失败次数过多会触发实例锁定（默认 5 次 / 10 分钟）——**调试编码时不要拿生产账号猛试**，
先用一个错误账号确认"返回的是 JSON 还是 HTML"，能区分编码问题和凭据问题。

### 2.5 验证码开关

验证码是实例级开关，不是客户端能绕的：

- 登录页内联 `PageInitParams[0].IsOpenVerifyCode`；
- 开关位置：`系统设置 → 系统参数设置（/SYSN/view/comm/syssettings.ashx）→ 系统安全策略（/SYSN/view/settings/login/safesetting.ashx）`；
- 表单项 `radio name=IsOpenVerifyCode`：**value=0 开启 / value=1 关闭**（与直觉相反）；
- 关闭后 `yzmcode` 留空即可登录；回滚就是勾回"开启"；
- 影响整台实例（所有终端），ERP 升级可能复位，升级后要复查：

```bash
curl -s 'http://<host>:<port>/sysn/view/init/login.ashx' | grep -o '"IsOpenVerifyCode":[a-z]*'
```

## 3. 价格方案

### 3.1 为什么必须逆向

- OpenAPI 230 个接口里没有任何"价格/方案/报价"端点；
- 产品列表（billlist）只返回 `price2jy`（建议售价）与 `unitPrices`（**产品档案单位价**）；
- 实测：给 billlist 传 `company=4787`（有专属价格方案的客户），返回的价格与 `company=0` 完全一致；
  加 `quantity`、`isScheme`、`scheme`、`priceScheme`、`psid`、`priceType` 等参数都无效。

结论：**价格方案只在销售单据内部生效，不进入商品接口**。要拿到它，只能读方案页面。

### 3.2 方案详情页

```
GET {base}/SYSN/view/sales/ladderPrice/CustomerPriceSchemes.ashx?ord=<掩码>&view=details
```

- 掩码：`"PW2_" + base64(方案 Id 的十进制字符串倒序)`。例：Id=7 → `"7"` → `"7"` 倒序还是 `"7"` → `Nw==` → `PW2_Nw==`；Id=123 → `"321"` → `MzIx` → `PW2_MzIx`。
- 有效页 42–44KB；无效 Id 返回 200 + 约 8.2KB 的"空壳"页面——**不能只看 HTTP 状态**。
- 判据：页面里含 `PageInitParams[0]=` 且长度 > 20KB。

页面数据在 `window.PageInitParams[0]=<JSON>;` 里。JSON 内可能有嵌套的 `__json:{...}` 字符串，
所以**不能用正则截到分号**，要按花括号配平并在字符串状态里跳过 `\"` 与 `\\`（实现见 `schemes.rs::extract_page_params`）。

### 3.3 结构

```text
PageInitParams[0]
├── name: "价格方案"                     # 页面标题，不是方案主题
├── groups[0].fields[]                  # 方案基本字段（{dbname,title,value}）
├── groups[1].fields[0].listview        # 客户表 {headers[], rows[][]}
└── groups[2].fields[0].listview        # 商品表 {headers[], rows[][]}
```

**方案字段**（按 `dbname` 取）：

| dbname | 含义 | 备注 |
| --- | --- | --- |
| `Title` | 方案主题 | |
| `IsTax` | 是否含税 | |
| `CustomerDimension` | 客户维度 | 2 = 指定客户 |
| `LadderPrice` | 是否启用阶梯价 | 启用时本进程不计算 |
| `EffectTime` | 有效期 | `"2026-12-03 13:14:49至2027-12-31 13:58:54"`，用"至"分隔；格式 `YYYY-MM-DD HH:MM:SS`（+08:00）；空串=不限；单边可只写一侧（`"起至"` / `"至止"`） |
| `OrderIndex` | 重要指数 | 取价优先级 |
| `CreatorName` / `InDate` / `Remark` / `Id` | 创建人/时间/备注/Id | |

**EffectTime 解析是严格的**：空串/纯空白 = 不限（两侧都不限）；含"至"则两侧按 `%Y-%m-%d %H:%M:%S` 解析，
某一侧为空表示该侧不限。以下情况一律视为**解析失败**（不是"不限"）：缺"至"分隔符、日期格式非法、
"至"两侧都为空、字段整个缺失（说明页面结构变了）。解析失败会让整次刷新失败并保留旧镜像——
所以升级智邦后必须抽查真实值的格式，见 §8。

**客户表**（`headers[].dbname` → 值）：

| dbname | 含义 |
| --- | --- |
| `CustomerId` | 客户 Id（与 billlist 的 `company` 同体系） |
| `TelId` | `__json`，`links[0].title` 是客户名称 |
| `Khid` | 客户编号，如 `KH001` |
| `PersonName` | 联系人 |

**商品表**：

| dbname | 含义 | 备注 |
| --- | --- | --- |
| `ProductId` | 商品 Id（与 billlist 的 `ord` 同体系） | |
| `Title` / `Order1` / `Type1` | 名称 / 编号 / 型号 | |
| `Unit` | 单位 | `__json`：`fieldvalue` = 单位 Id；`source.options` = 可选单位列表 `[{n:"件",v:368},...]` |
| `Pricejy` | 建议进价 | |
| `PriceSj` | 建议售价 | 数字 |
| `SalePriceFormula` | 销售单价 | 字符串，**可能为空串** |
| `StairPriceJson` | 阶梯价原始数据 | 不解析 |
| `Remark` | 行备注 | 如「10送2」「月返利5+陈列费5」 |

**取价**：`SalePriceFormula` 非空用它，否则用 `PriceSj`。

金额的 JSON 类型因列而异（2026-12-04 实测 5 个方案 10 行）：`SalePriceFormula` 是字符串（`"53"`、`"155"` 或空串）；
`PriceSj` / `Pricejy` 是 **JSON 数字**（`53`、`0`），不是 6 位小数字符串——6 位小数（`"53.000000"`）是移动端
`unitPrices` 的格式，两者不要混。网关 `cell_text` 对数字走 `serde_json::Number::to_string()`：整数走 u64 精确路径，
小数走 f64（`53.10`→`"53.1"`，`110.000000000000`→`"110.0"`，数字原样、尾零不保留；f64 只有约 15–16 位有效数字，更长的小数不保证），
再额外给万分之一元整数 `price_e4`（纯字符串解析，不过浮点）。当前实例方案价全是整数，小数路径尚未被真实数据触发。

### 3.4 客户价格策略列表与分页

2026-12-28 受控浏览器只读观察 `/SYSN/view/sales/ladderPrice/CustomerPriceSchemesList.ashx`：页面显示 336 条、`pagesize=100`、`pageindex=1`、`pagecount=4`，`PageInitParams[0].listview.id=MainList`，列表 `headers` 中的策略主键列名为大写 `ID`，`rowindex=99` 对应壳页长。调用 `window.__lvw_GotoPageIndex` 翻至第 3 页后发出同一路径 `?jax=zb` 的 POST。实际回调分页元数据可能返回 `pagesize=10`，这与壳的 100 不冲突。Bridge 以首个成功回调的 `page.pagesize`、`recordcount` 和 `pagecount` 作为后续请求的权威值，并按该 pagesize 计算 `endpos`。后续回调必须保持这三项一致。

```text
GET  /SYSN/view/sales/ladderPrice/CustomerPriceSchemesList.ashx
POST /SYSN/view/sales/ladderPrice/CustomerPriceSchemesList.ashx?jax=zb
```

POST 表单 `Content-Type` 为 `application/x-www-form-urlencoded`，字段包括 `__Command`、`__ViewState`、`__ListViewID`、`__HeadersConfig`、`__ListViewPageInfo`、`__ListViewSubtotal`、`__ListViewUiInfo`、`__SearchRecordID`、`__ajaxsign`、`__sys_msgid`。分页 JSON 中 `isdbsize=true`、`pagesize=100`、`pageindex=3`、`pagecount=4`。响应的 `headers[].dbname` 使用大写 `ID` 定位策略编号，`rows` 提供当前页数据。Bridge 以请求页码递增，要求响应页码、记录总数和页数一致，拒绝重复 ID 或最终 ID 数与 `recordcount` 不符的结果。最多读取 50 页，分页不完整时报错并保留旧镜像。

2026-12-28 后续受控浏览器采集并成功重放全部四页。四页均为 HTTP 200、`application/json`，响应含 `page/headers/rows`，18 列行数组，行数为 100/100/100/36，合计 336 个唯一策略 ID。脱敏结构投影保存在 `src/fixtures/price-schemes/page-1.json` 至 `page-4.json`。客户/策略名和价格等业务值已清除，ID 替换为合成值 100001..100336；为保持解析和分页结构，保留 CustomerDimension=2、btnOpen=1 等枚举/标志结构值，以及 OrderIndex、Creator、ListType 的结构性数值占位。

差异实验确认，省略 `__sys_msgid=sdk_sys_ListViewCallBack` 时返回 HTTP 200、`application/json; charset=utf-8`，正文为 22526 字节的 `<ajaxscript>app.LoadCssFile(...)` 包装。使用页面根 `PageInitParams[0].viewstate` 则返回 3844 字节 `text/html`。代码使用 `listview.viewstate` 与精确的回调消息键，解析器对 ajaxscript/HTML 显式报错，只在错误文案记录状态、类型和字节数。该实验没有提供完整脚本包装的数据边界，因此不尝试执行脚本或从包装内猜测提取 JSON。

2026-12-28 使用独立本地候选与受管账号复现，原始 GET 壳为 HTTP 200、text/html、约 27KB，listview.loadstate=noload、rows=[]、recordcount=0、pagecount=0、pagesize=100、pageindex=1。直接用这个尚未初始化的 listview.viewstate 调 sdk_sys_ListViewCallBack 返回 HTTP 200、text/html、3844 字节系统错误，栈定位 CustomerPriceSchemesSourceQuery.get_IsOpens。补齐 headers/UI/SearchRecordID/startpos 仍复现同一错误。

页面实际加载的 zlib.comm.report.js 中 OnCreateBodyPage 先执行 Report.ReportSubmit，使用 __msgid=ReportCallBack、页面根 viewstate、__SearchDatas、__UrlAttributes、排序字段、原 headers/UI、page、TreeInfo/Subtotal 初始化查询。IsOpen 等 drformat=array 的检索项必须显式传空数组，省略所有检索项同样触发 get_IsOpens 错误。Bridge 为全量镜像显式传递空数组/空文本，清除默认日期与保存检索影响。该读取回调返回 HTTP 200 application/json，首屏为 100 行、336/4，包含已初始化的 listview viewstate。此后才以 __sys_msgid=sdk_sys_ListViewCallBack、初始化返回的 listview viewstate、headers/UI/reportsearchrecordid 翻第 2..4 页，endpos=99、startpos=null，页间总数和最终唯一 ID 数严格校验。兼容 Report 回调的直接 listview 对象及 listview 属性结构，不执行 callbackscript。

候选正常 fetch_scheme_ids 真实读取四页共 336 个唯一 ID，第 3 页目标策略包含于结果，详情 HTTP 200。本地 Mirror::lookup 使用该策略真实客户/商品/单位命中且价格一致，验证只输出布尔结果。回环夹具覆盖原始 noload 壳、Report 初始化、后续页聚合与第 3 页失败原子返回错误。v2.0.25 原失败 POST 正文未留存，本次复现确认当前代码缺失初始化，但无法确定历史失败字节流。

### 3.5 策略 Id 来源与显式白名单

详情接口只能按 Id 取。当前默认从上一节验证过的客户价格策略列表分页取得 Id；旧的详情 Id 枚举路径已不用于默认刷新。

- 列表页 `CustomerPriceSchemesList.ashx` 的 `PageInitParams` 只有空行表格模型，行数据由 `?jax=zb` WebForms 回调分页返回；
- 默认逐页读取列表返回的策略 Id，再读取详情；列表分页不完整会使整次刷新失败并保留旧镜像；
- `ZB_SCHEME_IDS=3,4,5,6,7` 仍可作为显式白名单，配置后直接读取这些详情并跳过列表回调；
- `ZB_SCHEME_SCAN_MAX_ID` 仅为旧配置兼容保留，默认分页刷新不会使用它。

实测：`1..15` 中有效为 3/4/5/6/7，其余 8.2KB 空壳。

### 3.6 合同添加页（自定义字段下拉选项）

```
GET /SYSN/view/sales/contract/contract.ashx?view=Add
```

- **只读页**：一个 GET 返回完整页面，不加锁、不产生单据。网关只用它读字段下拉选项。
- **严禁用 `view=Modify` 取选项**：合同修改页是写操作会话，会给合同加锁；只有
  `contracts.rs` 的明细字段补写才用它，且必须走独立的 `ZB_SAVE_USER` 账号。
- 页面同样是 `window.PageInitParams[0]=<JSON>;`。**HTML 里没有 `<select>` 标签**（下拉由前端
  用 JSON 渲染），不要用正则解析 HTML，也不要用正则截到分号；用流式 JSON 解析器读一个完整值。
- 字段结构不固定：可能出现在 `groups[].fields[]`、`fields[].listview.headers[]`、`children`
  等任意嵌套位置。网关按 `dbname` 递归索引，不拼 `@contractlist_` 前缀。
- 字段形状：`{dbname, title, source: {options: [{n, v}, ...]}}`；`n` 是显示文本，`v` 是提交值，
  数组顺序就是页面顺序。缺失 `source.options`（或空数组）= 不是下拉。
- 2026-12-08 实测：

| dbname | title | 选项数 | 备注 |
| --- | --- | --- | --- |
| `sysIcusIInheritIdIidI4102` | 业务类型 | 8 | 明细自定义字段；正常、赠送、样品、促销、客情关系、补损、市场活动、展会样品；`v == n` |
| `!B__SysCusmf_0_11001_3974_0` | 运费承担方式 | 4 | 表头自定义字段 |
| `sysIcusIInheritIdIidI4089` | 优惠政策 | 5 | 明细自定义字段 |
| `sysIcusIInheritIdIidI4088` | 运费支付方式 | 4 | 明细自定义字段 |
| `invoiceType` | 票据类型 | 18 | 页面内置字段 |

实现见 `fields.rs::parse_catalog`；接口契约见 [API.md](API.md#get-v1fieldsdbnameoptions)。

### 3.7 物流公司列表（`?jax=zb` 列表回调）

智邦的通用列表控件是 **WebForms + ajax 回调**：页面只给模型，行数据靠 POST 回同一个 url
（加 `?jax=zb`）由服务端渲染成 JSON。`设置物流公司` 页就是这套：

```
① GET  /SYSN/view/store/sent/ExpressCompany.ashx
② POST /SYSN/view/store/sent/ExpressCompany.ashx?jax=zb
   Content-Type: application/x-www-form-urlencoded
```

**隐藏域**：DOM 里是 `#__viewstate_lvw_MainList`。注意它不是页面里那个 `__ViewState`，
而且这个页面**HTML 源码里没有这个 `<input>`**：它由页面脚本从
`window.PageInitParams[0].listview.viewstate` 生成（实测 2026-12-09）。所以一次抓取只要
「1 次 GET + N 次 POST（N=页数）」，不需要跑 JS；网关优先读隐藏域（若将来改成服务端渲染，
值必须是 `GZ$` 开头，空串/模板占位会回退），否则用 `listview.viewstate`。

参数表（2026-12-09 实测，除 `__ViewState` 外都是固定值）：

| 参数 | 值 | 说明 |
| --- | --- | --- |
| `__Command` | 空 | |
| `__ViewState` | `listview.viewstate`（以 `GZ$` 开头） | **不是**页面的 `__ViewState` |
| `__ListViewID` | `MainList` | 取 `listview.id` |
| `__HeadersConfig` | `[]` | |
| `__ListViewPageInfo` | `{"selpos":0,"isdbsize":true,"recordcount":0,"pagesize":500,"pageindex":1,"pagecount":1,"IsApplyFormuled":1,"NullDataNeedFormuled":0,"endpos":499}` | 见下 |
| `__ListViewSubtotal` | 空 | |
| `__ListViewUiInfo` | `{}` | |
| `__ajaxsign` | `1` | |
| `__sys_msgid` | `sdk_sys_ListViewCallBack` | |
| `__SearchRecordID` | **可省略** | 实测省略照样返回全量 |

`__ListViewPageInfo` 的关键字段：`pagesize` 是每页行数（网关固定请求 500），`pageindex` 从 1
开始，`endpos = pageindex * pagesize - 1`，`pagecount` 是总页数（第一页可以传 1，网关后续页回填
响应值），`recordcount` 第一页传 `0` 服务端也会自己算。翻页时 viewstate 可以继续用第一页那个
（实测第二页仍返回正确行），只需改 `pageindex`/`endpos` 并把第一页的 `recordcount` 回填。

网关的翻页规则（`logistics.rs::fetch_companies`）：用**本次请求的** `pageindex` 递增，不用响应
回显的页号；`recordcount` 只认第一页（后续页变小或为 0 不覆盖）；每行按 `id` 去重，最后拿
**去重后的行数**与第一页 `recordcount` 比较，不等就报错（有重复行或分页取不全），不会把缺行
当成成功。

响应是 JSON 对象（不是页面）：

```json
{
  "headers": [{"dbname": "id", "title": "id"}, {"dbname": "sort1", "title": "sort1"}, ...],
  "rows": [[974, "示例物流<font color=red>（手动）</font>", "", 389, 0, "启用", ...]],
  "page": {"recordcount": 387, "pagesize": 500, "pageindex": 1, "pagecount": 1}
}
```

坑（都是实测踩到的）：

- **`rows` 是数组不是对象**，按 `headers[].dbname` 建索引取值。列顺序随 `pagesize` 变化
  （实测 20 与 500 的列集合相同但顺序不保证），单位格可能是**数字**（`id`、`gate1`、`isStop`），
  不能只按字符串解析。
- `sort1` 带 HTML：`<font color=red>（手动）</font>`、`（未对接）`；先剥标签再剥后缀。
- `headers` 里还有 `Stoptxt`（启用/停用文本）、`Stopbtn`/`Stopbtntips`（操作按钮与确认文案）、
  `delShow`/`detailShow`，都是页面控件，不要当业务字段。
- 2026-12-09 实测（pagesize=500、pageindex=1，与网关实际请求一致）：`recordcount=387`、
  `pagecount=1`、387 行；`isStop=0`（启用）41 条，名称含「手动」4 条，含「未对接」372 条，
  其余 11 条无后缀（算已对接）；统一社会信用代码几乎全空。翻页能力另用 pagesize=200 验证
  （第一页 200 行、第二页 187 行，合计 387），网关固定用 500/页，只有超过 500 行时才会发第二次
  POST。

实现见 `logistics.rs`（`parse_list_state` / `build_form` / `parse_rows`）；
接口契约见 [API.md](API.md#get-v1logistics-companies)。

### 3.8 客户收货地址与合同收货地址（2026-12-16 只读抽查 + 未验边界）

2026-12-18 的单次真实 ego-browser 合同地址修改 E2E 与实施边界（不重放）见 [docs/DESIGN-CONTRACT-ADDRESS-MODIFY.md](DESIGN-CONTRACT-ADDRESS-MODIFY.md)。该证据确认了 Modify 整单保存路线及 addresslist 八列、三可保存列、linkbox 与根/叶动态令牌形状；没有证据证明存在可用的专用窄写接口。


实现与验收边界见 [SHIPPING-ADDRESSES.md](SHIPPING-ADDRESSES.md)，对外契约见 [API.md](API.md)。
离线契约版本 `shipping-addresses/v1` 的隔离回环入口见 API.md/`tools/shipping-loopback/loopback.py`；
它只连接本机合成假上游，不代表生产页面结构或真实可写性。
2026-12-16 通过现有生产网关做了严格只读抽查（单并发、未新增登录或重登、未打开 `view=Modify`、
未写入；仅记录结构/字段名，不保留真实行值）。结论与未验项分开记录如下：

**已有实证：**

- 客户收货地址来源不是「库存 › 物流管理 › 物流设置 › 收货信息管理」
  (`/SYSN/uview/stock/Pages/Logistics/ReceiveGoodsList.ashx`)；后者列含收货人/手机/电话/地址/
  关联客户/关联供应商/备注，是另一套物流设置页。
- 销售合同添加页 `contract.ashx?view=Add` 的 `addresslist` 中 `receiver` 列是 linkbox，
  autocomplete `url` 指向 `../../../../SYSN/view/store/sent/sendaddresslist.ashx?company=@[company]`，
  `returndatacols` 映射 `addressId=id, receiver=receiver, mobile=mobile, phone=phone,
  AllAddress=AllAddress, zip=zip, DeliveryRemark=DeliveryRemark`。因此客户多收货地址列表来源是
  `/SYSN/view/store/sent/sendaddresslist.ashx?company={customer_id}`。
- 该地址列表壳 `GET ?company={id}` 返回 200，标题「收货地址」，`PageInitParams` 中
  `listview` 为 `MainList`（`keyfield=id`、`loadstate=noload`、空行 `rows=0`、
  `page{recordcount:0,pagesize:10,pageindex:1,pagecount:0}`），可见列
  `receiver/手机/固定电话/收货地址/邮编/DeliveryRemark` 加隐藏 `id`，**没有客户/供应商列**；
  按钮「添加收货地址」指向 `SendAddress.ashx?fromtype=list&company={id}&dataType=0`，该添加页
  `uistate=add`，含 `receiver/phone/mobile/AreaIds/AreaSelect_0..3/Address2/Address/zip/
  istelDefault`（设为默认复选框）与 `DeliveryRemark`。列表 `editmodel=false`、`caninsert=false`。
  列表回调 `?company={id}&jax=zb` 的真实 POST 响应在本轮**未能经现有网关执行**
  （`/v1/raw` 仅 GET/HEAD、无 WebForms POST 转发、独立身份未确定），协议/行结构/分页/默认
  标记仍待管理员按 [SHIPPING-ADDRESSES.md](SHIPPING-ADDRESSES.md) 第 4 节回传最小结构。
  列表没有客户列，无法从响应复核归属；在 `company` 服务端过滤隔离性未验证前，真实进程的
  客户列表读取硬禁用（即使打开环境开关也返回 `500 config_error`、不访问上游），仅离线模拟器可用。
- 合同添加/详情页 `addresslist` 真实列（按顺序）：
  `addressId`(hidden, cansave=true)、`receiver`(linkbox, cansave=true)、`mobile`、
  `phone`、`AllAddress`、`zip`、`DeliveryRemark`、`Areaid`(hidden, cansave=true)。
  **只有 `addressId/receiver/Areaid` 可保存**，其余收件快照列无 `cansave`。空白行形态为
  `addressId=0`、`receiver="__json:{\"fieldvalue\":\"\",\"links\":[]}"`、`AllAddress=" "`、
  `Areaid="0"`。非空 `addresslist` 行尚未观察到（两份授权只读历史合同均为空白行）。
- 合同列表页 `detailsurl` 指向 `/SYSN/view/sales/contract/ContractDetails.ashx?ord={ord}`；
  该页标题「合同详情」，存在 `Company`（标题「关联主客户」）、`SpStatus`（标题「审批状态」）、
  `Complete1Name`、`mZt1`、`mZt2`、`PlanPreStatus` 与 `addresslist`，但页面仍返回
  `uistate=modify` 且 `control.lockwatch=true`，含「修改」按钮指向
  `contract.ashx?view=Modify&ord=...`。GET 是否加锁、锁释放方式未证实，已停止重复打开。
- OpenAPI `POST /webapi/v3/sales/contract/detail` 传 `ord` 返回 200 JSON（`Data/Code/Msg`），
  `Data` 含 `Htid/SpStatus/Complete1Name/mZt1/mZt2/PlanPreStatus/contractlist/addresslist/
  paybacklist/paybackInvoicelist/execListview/sendlist/kuoutlist/Changelist` 等；两份授权历史合同
  `Data.addresslist` 均为 `[]`，**没有客户 ID 字段**。`contract/detail` 空 body 可能返回任意
  真实合同（既有坑），调用必须传 `ord` 并回查 `Data.Htid`。
- 移动端 `POST /sysa/mobilephone/salesmanage/contract/billlist.asp` 的 `htbh` 和 `title` 都是模糊条件（帮助 50）。输入完整编号曾返回
  `body.source.table.{cols,rows,page}`，`cols[].id` 含 `ord/htid/khmc/moneyall/...`，`ord`
  为字符串；负例空结果 `recordcount=0, cols=0, rows=0`。列中没有收货地址，`khmc` 为散列化
  客户名，不能当客户主键或归属校验依据。
- 帮助 50 的 `datatype=tel` 模式用输入 `ord` 指定客户数字主键，输出 `ord` 仍是合同主键。已有只读核对用空 `session` 和 `cmdkey=refresh`，`datas` 依次传 `htbh`、`pagesize=50`、`pageindex=1`、`datatype=tel`、`ord`。同一完整编号两轮主客和异客分别返回 1/0/1/0 行，命中时 25 列且 `htid` 精确一致，未命中时零列零行。该条件供交叉核对客户，不能证明本次请求创建了该合同。回环保留普通查询和原兼容列，按客户过滤后分页，仅接收正整数客户键。
- 离线核对帮助 47，移动新增有 `company/htid/title/@contractlist` 和交货地址 `jh_intro4`。帮助 313 的 OpenAPI 新增列出 `CompanyName/HTId/Title/contractList/DeliveryAddress`，返回列出 `Code/Msg`。未见原子请求流水、直接返回合同主键的选项、合同收货五项输入或逐行 4023 的写入承诺。
- 帮助 269 的详情以 `ord` 入参，返回列出 `Htid/Title/SpStatus/CurSp/FkDays`、`contractlist` 下的 4023、4093、4103、4091、4955、4962 及 `addresslist` 下的 `receiver/mobile/phone/AllAddress/zip`。未列出返回的合同 `ord`、`CompanyId` 和明细 `Id`。可读字段不能证明新增可写，列表不能补足直接回执。
- `completion-submission/v1` 仅在隔离上游模拟同一修改表单保存明细与地址。模拟专用参数 `__completion` 和 `__commit_version` 没有正式协议依据。保存响应、独立详情和 Web 地址回读、是否进入待审批分别记录。待审批即使整单一致仍阻止新写。正式地址列可保存性、条件校验、锁释放及审批人绑定均未证实。
- 同品拆赠的 4102、4089、4023、4090、4091 在帮助 269 可读。帮助 313 及移动商品操作 42、43、45 未承诺新增保留这五项、`IsGift` 或请求行映射。既有修改页保存回读证据只覆盖补写。隔离回环以一条付费行（数量 1 或 2）和一条赠送行（数量 1）验证，按商品编码、单位、数量、单价、优惠、赠品标志唯一匹配，再核对五项及行键。允许换序，缺字段、合并、角色或金额错配均拒绝。无原生映射时相同签名无法认领。复跑 `cargo build --locked --offline --features shipping-simulator && python3 -B tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge`，不代表正式新增已支持。
- 仓库已有文档与功能手册中未发现已文档化的等价只读 OpenAPI 或移动端客户地址查询；
  **没有证据不猜测路由**（`/v1/openapi` 只转发 `/webapi/v3`，`/v1/mobile` 只转发
  `/sysa/mobilephone`，`/v1/raw` 仅 GET/HEAD）。

**2026-12-17 补测**（脱敏细节见 [SHIPPING-ADDRESSES.md](SHIPPING-ADDRESSES.md) §1）

**2026-12-18 跨页字段比对（Ord=132 测试合同，v2.0.13 生产网关只读）**：用生产 Bridge
`/v1/raw` 在同一会话下分别读取 `ContractDetails.ashx?ord=132` 与
`contract.ashx?view=Modify&ord=132`，对两页 `PageInitParams` 表头叶子字段（`header_leaf_fields`）
逐字段比对：

- 仅 Details 页存在：`complete1name`、`cursp`、`mzt1`、`mzt2`、`planprestatus`、`spstatus`
  （只读状态字段）。旧版 `contract_revision` 把字段存在与否纳入摘要，GET（Details）与 PUT 写前
  校验（Modify）的合同版本必然不同，正式写入被误判 `409 state_conflict`
  （`validation_stage=pre_write_contract_version`）——这是跨页冲突的直接根因。
- 两页共有但取值不同：`CKAccModel`（空 title，uitype selectbox，Details=0、Modify=1），
  属页面 UI 模式字段，不得纳入稳定业务版本。
- 两页共有且经 canonical 取值后相等的业务字段：`company`、`htid`、`title`、`money1`、`extras`、
  `fkdays`、`chance`、`invoicemode`、`invoiceplan`、`paybackmode`、`intro`、`intro1..intro6`、
  `person1`、`person2`。同字段两页 `uitype` 可不同（company htmlfield/linkbox、
  title htmlfield/textbox、invoicemode selectbox/radioboxs），必须按 canonical 取值比较，
  不能要求控件形态一致；`company` 只取真实 `customer_id` 主值，绝不用 links title 兜底。

据此 `contract_revision` 改为上述跨页稳定业务字段白名单：字段名比较 trim + 小写；白名单字段
缺失、null、空串与空白串归一为同一「空」值；金额/天数字段（money1/extras/fkdays）按数值语义
规范化；字段重复或包装畸形拒绝。正式提交后回读（Modify → ContractDetails）同样改用该投影比较，
不再做整树深比较；正式待核摘要改为绑定本次目标地址，可被只读 GET 重算核销（见
[SHIPPING-ADDRESSES.md](SHIPPING-ADDRESSES.md) §6 与 [API.md](API.md)）。

**2026-12-18 Modify 页分组容器形态（v2.0.15 人工设址 502 根因，Ord=132 脱敏）**：
v2.0.15 人工设址 PUT 在任何保存 POST 之前即返回 502（`整单表单无法无损保留：分组有独立值或字段名`）。
实证 Modify 页 `groups[].fields[]` 中存在**自带 dbname 的分组容器**（如 `companydiv`）：

- 分组的 `dbname` 只是布局元数据（标识容器 div），智邦提交的是它的 `children[]` 子字段，
  不是分组名本身（`b_f_sv_companydiv` 不会出现在保存表单里）；这与 §3.5 合同添加页
  「字段可嵌套在 children 任意位置、按 dbname 递归索引」的结论一致。
- 分组自身带 `value` 时按独立字段与子字段一并保留（PR #27 合入语义：`b_f_sv_{分组 dbname}`
  与子字段同时提交）；父值无法无损还原（对象、null、控制分隔符、畸形或带关联的 `__json` 包装）、
  父值分组缺 dbname、子字段与表头重名仍在保存前拒绝（宁可 502 也不丢整单数据）。
- 网关实现见 `src/shipping/preserve.rs::Layout::fields`：分组 dbname 视为元数据并递归子字段；
  回归测试见 `contract_form_retains_named_groups_and_their_children`（PR #27）与
  `contract_form_named_groups_keep_strict_rejections_beyond_parent_values`（严格拒绝边界）。

**2026-12-18 Modify 页叶控件缺 value 与浏览器取值规则（第二轮 502 根因，Ord=132 只读）**：
PR #27/#28 合入后，人工设址 PUT 仍会在任何保存 POST 之前返回 502
（`整单表单无法无损保留：字段值无法无损还原`）。对 Modify 页 `PageInitParams` 的只读观察
（未再次写入、未触发保存）确认表头叶控件存在缺 `value` 的形态，并在真实 Modify DOM 直接
只读运行 `Bill.getBillData` 核对取值规则：

- 普通输入控件（`textbox`/`hiddenbox`/`intbox`/`editorbox`）缺 `value`：DOM 控件 `value=""`，
  按空串提交；`defvalue` 是布局默认值，**不能**代替 `value` 参与提交。
- `textlabel`：提交的是渲染后的 `label.innerHTML`，其**初始化来源是 `defvalue`**；实测
  `slectBzHl` 的 PageInitParams `value` 与实际提交值不同，`value` 不参与 textlabel 提交。
  仅非空 `defvalue` 有实测依据。
- `nullspace` 是布局占位（dbname 常以 `@` 开头，如 `@field_i__1`），`button` 是页面按钮
  控件；两者均不出现在 `Bill.getBillData`，重建时跳过不提交。
- 网关实现见 `src/shipping/preserve.rs::leaf_text`：四种输入控件缺 value 按 `""` 重建；
  textlabel 仅取非空 `defvalue`（即 innerHTML 的初始化来源；缺/null/空串 `defvalue` 无法
  从 PageInitParams 确定渲染值，按 `reason=defvalue-absent/defvalue-null/defvalue-empty`
  拒绝，不猜 `""` 也不用页面 value）；nullspace/button 跳过。显式 `value: null`、未知/缺失 uitype、对象/浮点值、
  控制分隔符、畸形或带关联的 `__json` 包装仍全部在保存前拒绝；拒绝信息只携带
  dbname/uitype/reason，不含字段值。回归测试见
  `contract_form_rebuilds_browser_bill_values_for_modify_page_shape`（严格按可见模型语义的
  合成夹具：slectBzHl 页面 value="0"、defvalue="0.5"、提交 "0.5"，无 PII）、
  `contract_form_keeps_strict_rejections_for_unknown_value_shapes` 与
  `shipping::preserve::browser_value_tests`。
- 未验证边界（保持拒绝，不猜测）：textlabel 无非空 `defvalue`（含空串）时浏览器的实际
  提交值（无法从 PageInitParams 确定 innerHTML）；`nullspace`/`button` 携带 value/children 的
  形态（按分组/占位既有规则处理）；其他 uitype 缺 value 的行为（无观察证据，不跳过
  不默认）。

**2026-12-18 真实选址保存流程与 `b_f_sv_addresslist` 序列化（第三轮实测）**：用户在
真实浏览器完成完整流程：Modify 页点收货地址字段右侧放大镜
（`div.autocompleteico[fordbname="@addresslist_receiver_0_1"]`）打开 `sendaddresslist.ashx`
选择页，点「点击选择此收货地址」回填收件人/手机/电话/详细地址后点「保存」。已抓到真实
保存请求 `POST contract.ashx?view=Modify&ord=...`，整单表单确实带 `__uilayout`（布局
JSON，含 `addresses` 组的 `addresslist`/`upDeliveryAddress` 与 `shipaddresses` 组的
`ShipAddressList` 声明）；CDP 抓包 `postData` 截断在 4000 字符、全部被 `__uilayout`
占用，`b_f_sv_addresslist` 的值未落入抓包，序列化形态由同页只读运行的 `Bill.getBillData`
钉住：

- `Bill.getBillData` 产出的 `addresslist` 字段（即提交的 `b_f_sv_addresslist`）在空白
  地址行实测长度 35，恰等于 `addressId<01 03>receiver<01 03>Areaid<02 04>0<01 03><01 03>0`
  ——**浏览器按 cansave 列序列化，只提交 addressId/receiver/Areaid 三列**；8 列表头本身
  76 字符，任何包含 mobile/phone/AllAddress/zip/DeliveryRemark 的形态都远超 35，空白行
  mobile 是空串而 Areaid 是 "0"，也排除其他三列组合。网关 `preserve::form` 的
  `save_columns` 三列序列化与浏览器一致；**不得**按页面网格 8 列展开提交。
- 选址后页面模型 `lvw_JsonData_addresslist` 仍是完整 8 列：`addressId` 是数字、
  `receiver` 是对象（`fieldvalue` 为空、`links[0].title` 为收件人显示名、DOM 隐藏 input
  value 为空而显示 input 是收件人）、mobile/phone/AllAddress 已回填、zip/DeliveryRemark
  空串——8 列只是页面网格模型，不进入提交序列化。未保存的选址行 Areaid 保持 "0"，
  不是地区引用；保存重开后（服务端按 addressId 派生）Areaid 是真实数字地区键。
- `Bill.getBillDataItem` 的 `listview` 分支走 `Bill.SV.addListViewFieldData`；表头
  linkbox（如 `company`）提交隐藏 input 的 fieldvalue（实测 4 字符客户主键，非显示名）。
- **第四轮实测（同日，选址保存并重开后只读运行 `Bill.getBillData`）**：`addresslist`
  第一行三值为数字 `addressId`、**空串 `receiver`**、真实数字 `Areaid`——receiver 提交的
  是 linkbox 隐藏 input 的 fieldvalue（选址后为空），收件人显示名只存在于
  `links[0].title` 与显示 input，不进入表单；服务端按 addressId 派生收件人并回填
  links。**网关修复**：`preserve::form` 正式分支此前把 receiver 写成来源收件人姓名，
  与真实浏览器不一致，已改为提交空串（`("receiver", "")`），保留目标 `addressId` 与
  真实 `Areaid`；来源收件人姓名仍是前置必要条件（写后回读按地址引用确认需要它与
  服务端派生快照相等），但不再进入提交序列化。
- 保存成功后重新打开 Modify 页可见已持久化的完整地址行（收件人 linkbox 显示名、
  手机/电话/详细地址），与 2026-12-17 结论一致：服务端按 addressId 派生完整快照，
  提交的 receiver/Areaid 单元格值不决定持久化结果。
- 保存前置校验：明细物流列 `sysIcusIInheritIdIidI4023` 为空时保存被「不允许为空」
  弹窗拒绝，须先补齐才能保存。
- `__uilayout` 是布局 JSON（分组/字段与 `ui` 布局标志），网关解析的 PageInitParams 不含
  同构信息、没有可稳定复现的取值；且同端点的生产明细写入（`contracts.rs::build_save_form`）
  不带 `__uilayout` 已多次成功，证明服务端不要求该字段。网关继续省略，不盲造。
- 网关回归测试见 `real_shape_contract_form_serializes_three_cansave_columns_like_browser`
  （钉住三列序列化、空串 receiver、真实 Areaid、整单控制参数、不带 `__uilayout`）与
  `real_shape_selected_address_row_keeps_all_eight_page_columns`（选址后 8 列页面模型的
  读取解析：数字主键、linkbox 收件人、未保存行 Areaid="0" 不是地区引用、保存重开后
  真实地区键计入 area_key）；正式回环契约见 `tools/shipping-loopback/manual_address.py`
  （三列 POST 的 receiver 为空串，服务端按 addressId 派生快照）。
- 未验证边界：`__uilayout` 对服务端地址表处理的实际作用；receiver 提交非空值时
  服务端的行为（已无必要：网关与浏览器一致提交空串）。

**2026-12-19 Modify 页每读必变的动态令牌（`b_f_sv_TimeStamp`，Ord=132 只读诊断）**：网关
两次只读复读 Modify 页（未提交任何保存）构建的整单表单 `forms_equal=false`、跨页稳定投影
`revision_equal=true`、首差异键 `form_field="b_f_sv_TimeStamp"`；独立只读 GET 确认业务内容
未变。结论：Modify 页除根 `savetimestamp` 外还有叶字段 `TimeStamp`（页面模型 uitype 为 textbox，实际 DOM 是文本输入框，Bill.getBillData 将同名值序列化提交），两者都是
**每次读取都重新生成的服务端动态令牌**；按浏览器真实提交语义，保存时提交当次页面的最新值
（`__billsavetimestamp` 与 `b_f_sv_TimeStamp`），服务端用它做条件更新/重复提交判定，因此
复读期间它们的变化不是业务冲突。网关语义（1:1 对齐浏览器、保留安全门）：复读对账只忽略
这两个键（键名 trim + 忽略大小写），其余任何键的值或形状差异（含明细/物流网格单元格、
表头字段）仍按业务冲突拒绝；正式路径不再对两次 Modify 读取做整树比较（每读必变的令牌与
易变布局会必然误拒），改由「两页各自对 `expected_contract_version` 的稳定投影校验 + 表单
对账」保证；最终提交表单仍带第二次读取（当次页面）的最新令牌，绝不删除该字段、不用旧值。
模拟器协议不变（整树比较 + 整单基线，隔离夹具确定性）。回环 `manual_address.py` 开启
`volatile_modify_tokens`：mock 每次 Modify 读取都重新生成根/叶令牌，验证正式写放行且提交
最新令牌（断言 `__billsavetimestamp`/`b_f_sv_TimeStamp` 均为当次最新值）；业务字段（remark）
在两次复读之间变化仍 409 零提交。未验证边界：服务端对 `b_f_sv_TimeStamp` 的具体校验语义
（条件更新/重复提交判定的细节）；除 `savetimestamp` 与 `TimeStamp` 外是否还有其他每读必变
键（实测仅见这两个；出现新的差异键时仍按业务冲突拒绝，`form_field` 诊断只输出键名）。

限定客户的本地只读候选验证了 `MainList/keyfield=id` 与一次列表 POST，12 列、`id` 首列、单页两行。浏览器加载后的模型有 14 列，正整数 `id` 为第十列。解析按列名匹配，`AllAddress` 含地区和详细地址。网页重复加载及独立候选的主键和五字段均一致。隐藏 `IsTelDefault` 的空串不推断为布尔。未保存合同选址后 `addressId=id`，`receiver.links[0].title` 为显示名，`fieldvalue` 为空。正式旧网关无此路由。

后续授权的专用零元单经 Web 选择地址、补齐明细必填物流说明，并在 `newApprovers_0` 选择本人后提交一次。候选由共享审批节点决定，个人审批权限不足以保证入选。网页详情通过 `receiver.links[0].title` 确认显示名，Bridge 转发 OpenAPI 详情中 `addresslist` 从空数组变一行，主键和五项、配送备注均与来源匹配，`SpStatus` 为待审批，`CurSp` 与指定人相符。账期、备注及五项计算字段亦有差异，前值类型未留存。详见 [脱敏差异表](SHIPPING-ADDRESSES.md)。Bridge 保存身份未执行此次提交。

**仍未验证（不得当成已证实）：**

- `sendaddresslist.ashx?company={id}&jax=zb` 多页及空列表权限语义、默认标记及 `company` 参数服务端过滤隔离性；
  在过滤隔离性验证前真实进程列表读取硬禁用，不能仅凭请求参数返回地址。
- 非空合同 `addresslist` 原始 HTML 中 linkbox 包装、`fieldvalue` 与显示名的关系、跨单和审批后的快照稳定性。
- 合同详情/修改页的加锁与释放、审批状态实际枚举与保存是否重审、是否存在专用设址入口、
  `cansave` 限制下如何安全写入；真实写入当前硬禁用。
- 测试夹具已改用合成正整数行主键；`address_id`/`address_version` 是绑定客户+
  行主键/快照的本地哈希。真实样本只能进入脱敏合成夹具，不提交含客户名、电话、地址的页面。

## 4. 移动端接口

```
POST {base}/sysa/mobilephone/salesmanage/product/billlist.asp
Content-Type: application/json
{"session":"<OpenAPI Token>","cmdkey":"refresh","datas":[{"id":"company","val":"4787"},...]}
```

- 响应是 `{"header":{...},"body":{"source":{"table":{"layout":...,"cols":[...],"rows":[...]}}}}`；
  数据在 `body.source.table`，不是 `body.rows`；
- 商品列表固定列：`ord, cpname, cpbh, cpxh, unit, unitname, price2jy, fenlei, url, btnurl, unitPrices, units, unitjb`；
  `units` 是 `{单位Id: 单位名}`，`unitPrices` 是 `{单位Id: "价格字符串"}`，`unitjb` 是客户默认单位 Id；
- **不要**把 `/webapi/v3/ov1/salesmanage/...` 当成移动端路径：那个路径返回空 body（content-length 0），
  数据接口只有 `/sysa/mobilephone/...` 这一套。
- 翻页用 `datas` 里的 `pagesize` / `pageindex`（2026-12-04 实测，客户 4787 共 296 个商品）：
  `pagesize=200` 时第 1 页 200 行、第 2 页 96 行，两页 `ord` 无交集，拼起来与 `pagesize=500` 单页的 296 行**逐行同序**；
  `pagesize=500` 单页 0.5s 返回全部，能单页取完就别翻页——每次翻页都是一次独立请求，会多一次撞上 §5 握手丢包的机会。

## 5. 经验与坑

| 现象 | 原因 | 解法 |
| --- | --- | --- |
| 登录 POST 返回 4KB HTML | 编码顺序写反（先替换填充后换位） | 严格按 §2.2 |
| `{"Code":400,"Msg":"token无效"}` | Token 放在 body 或用了 Cookie | Token 必须放 `ZBAPI-Token` 头 |
| 移动端返回"需要登录" | 没传 `session` 或传了过期值 | 网关自动注入并重登 |
| 方案详情返回 8KB | Id 无效（已删除或不存在） | 用页面大小 + PageInitParams 双判据 |
| `PageInitParams` 解析出半个 JSON | 按分号截断 | 花括号配平 + 字符串状态机 |
| 有效期判断总是 false | 用 UTC 和北京时间字符串比较 | 固定按 +08:00 解释 |
| 合同单据价格对不上 | 方案价是"开单时"的价，历史合同不重算 | 以订单快照为准 |
| 浏览器裸导航方案页被踢回登录 | 页面依赖 ERP 外壳会话 | 用网关的 Cookie 直接 GET，不走浏览器导航 |
| 新建连接偶发挂 20–30s（`ov1/login`、移动端 `billlist` 都遇到过） | **本机到实例的网络路径丢 SYN**。本机只能经异地组网隧道（`utun4`，`10.88.0.2`，MTU 1420）到达 `192.168.2.49`，没有直连路由；隧道上 TCP 握手丢包重传，macOS SYN 退避 1/2/4/8/16s，连丢几次就超过 30s（2026-12-04 对照：绕开网关直接 `socket.connect()` 350 次里 2 次 10s 内握不上手、p95 168ms–3s；经网关 `pageindex=2` 170+ 次里 2 次 30.0s 后 502，都是空闲后的第一个请求，连发时全部 <1s）。`pageindex=2`、固定 `serialnum` 都已排除：同参数重复请求全部正常 | 客户端超时设为网关 `ZB_HTTP_TIMEOUT_SECONDS`（默认 30s）的 3 倍以上；**只对读请求**重试一次（第二次会复用已建好的连接或重新握手，实测必成）；不要为此调大网关超时，那只会把失败拖得更慢。数据量大时优先 `pagesize=500` 单页取完（296 行 0.5s），减少建连次数 |
| 想靠 `code` 区分「握手超时」和「上游报错」 | 区分不了，**而且不需要**：转发失败（连接/握手超时、上游 5xx、返回登录页、非 JSON）一律 502 `upstream_error`（转发路径没有旧值缓存；带缓存的接口如物流公司列表刷新失败时，有旧值会返回 200 + `stale:true`），这是契约设计（[API.md](API.md) 错误码表：`upstream_error` → 可重试 1 次）。超时只是其中一种，重试一次正好是它的解药。顺带：[src/error.rs](../src/error.rs) 里 `From<reqwest::Error>` 的 `is_timeout()` 分支是死代码——转发失败带 `context`，走的是 `From<anyhow::Error>`（2026-12-04 看 message 形态确认） | 读请求遇到 502 直接按契约重试 1 次，不用解析 `message`；写请求不重试（靠主系统自己按接口类型判断，与 `code` 无关）。排障时看网关日志的「转发失败」行，`total_ms≈30000` + `operation timed out` 就是握手超时 |
| `contract/detail` 传空 body 也返回 200 | 上游对缺失 `ord` 不报错，会返回某张真实合同（2026-12-04 实测） | 主系统必须传 `ord` 并回查 `Data.Htid` 等关键字段，不能把 200 当"有数据" |

写这张表的规矩：「原因」栏只填**有对照证据**的结论。只观察到一次、没有换变量复现过的现象，要么写明「仅 N 次、未做对照复现」并标日期，
要么挪到 §6 未解问题——不要把一次巧合写成因果。后来的人会把这张表当事实用。

## 6. 未解问题

1. **方案启用状态**：列表页 `IsOpen` 在表头里、数据行要二次 ajax，详情页没有该字段。目前镜像不区分停用方案。
   规避：业务停用方案时直接改有效期，或提供 `ZB_SCHEME_IDS` 白名单。
2. **阶梯价**：`LadderPrice=1` 时 `StairPriceJson` 的原样结构未验证；当前只透传不算价。
3. **单位换算率**：方案行只有单位 Id，没有"1 件 = 多少包"。换算率在商品档案里（`/SYSA/product/content.asp`），
   未纳入镜像；主系统如需换算要先自行取档案。
4. **合同写入时的价格校验**：智邦是否用方案价校验合同行价格（而不是只做提示），未验证。
   如果会校验，主系统提交的 `Price` 必须与方案价一致（含小数位）。
5. **价格精度**：实例 `SysConfig` 中 `PriceBit.Sale=6`，合同明细显示 4 位小数，移动端 `unitPrices` 给 6 位小数
   （如 `"2.500000"`）；方案页 `PriceSj` 虽是 JSON 数字，精度上限同样是 6 位。主系统若只存"分"，
   会出现 0.0001 元级误差；建议按万分之一元（`price_e4`）存。

## 7. 复现脚手架

Python（无第三方依赖）最小复现，用于升级后快速回归：

```python
import base64, json, random, urllib.parse, urllib.request

SALT = "2TebEh4m6d7g9z"
BASE = "http://<host>:<port>"

def swap(s):
    out = list(s)
    for i in range(0, len(out) - 1, 2):
        out[i], out[i + 1] = out[i + 1], out[i]
    return "".join(out)

def enc_value(v):
    b = base64.b64encode(v.encode()).decode()
    b = swap(b).replace("==", "mss2gdhb", 1).replace("=", "mssgdhb", 1)
    return f"{random.randint(0,9)}{random.randint(0,9)}{SALT}{b}"

def enc_body(pairs):
    return "\x01".join(enc_value(k) + "\x02" + enc_value(v) for k, v in pairs)

def login(user, password):
    body = urllib.parse.urlencode({"__zbservices_endata": enc_body([
        ("usname", "".join(f"%u{ord(c):04X}" for c in user)),
        ("password", password),
        ("yzmcode", ""),
        ("loginway", "1"),
        ("LangIndex", "zh_cn"),
        ("__msgid", "DoLogin"),
        ("__ajaxsign", "1"),
    ])}).encode()
    req = urllib.request.Request(f"{BASE}/sysn/view/init/login.ashx?jax=zb", data=body)
    req.add_header("Content-Type", "application/x-www-form-urlencoded")
    text = urllib.request.urlopen(req).read().decode()
    assert text.lstrip().startswith("{"), "编码写错了，服务端返回了登录页"
    return json.loads(text)
```

页面抓取与方案解析建议直接用网关的 `/v1/raw?path=...` 和 `/v1/price-schemes/{id}`，
避免再维护一份解析代码。

## 8. 升级后回归清单

- [ ] `GET /v1/raw?path=/sysn/view/init/login.ashx` 里 `IsOpenVerifyCode` 仍为 false（或改回手工验证码方案）
- [ ] `POST /v1/session/login` 成功，`phase=logged_in`
- [ ] `POST /v1/price-schemes/refresh` 的 `schemes` 数量与智邦列表页一致
- [ ] `GET /v1/price-schemes/{id}` 的 `effect_time`、`items[].unit_id`、`price` 与页面一致
- [ ] 抽查 1–2 个真实方案页，确认 `EffectTime` 实值确为 `%Y-%m-%d %H:%M:%S至%Y-%m-%d %H:%M:%S`（或空串）；
      格式变了就**不要**直接上严格解析——会全量刷新失败、镜像冻结，先按新格式改 `split_effect_time` 再合并
- [ ] 枚举一个 `CustomerDimension != 2` 的方案（如全客户/按分类），记录其 `CustomerDimension` 与客户表行数；
      当前实现**只按客户表包含关系取价、不校验维度**，这类方案只要客户表真含该客户就会命中；
      记录实测结果（`CustomerDimension`、客户表行数、是否命中）以决定后续是否要加维度过滤
- [ ] `GET /v1/logistics-companies` **按 id 去重后的行数**等于页面 recordcount，`enabled_count` 与页面「启用」一致；
      `sort1` 仍带 `<font color=red>（手动）</font>` / `（未对接）` 后缀（后缀变了对应 `manual`/`connected` 要改）
- [ ] 收货地址（只读证据见 §3.7）：`sendaddresslist.ashx?company={id}&jax=zb` 列表回调需按管理员
      最小脱敏结构清单核对 `headers/rows/page`、行主键、`__json`/空值、分页与默认标记及客户过滤；
      合同 `addresslist` 非空快照、合同详情页 `lockwatch`/锁释放、审批字段实际取值与自动审核/重审、
      专用设址入口与真实 `cansave` 限制仍待验证；真实进程列表/合同读取与写入均硬禁用
- [ ] 物流公司页仍有 `PageInitParams[0].listview.viewstate`（或隐藏域 `__viewstate_lvw_MainList`），
      `POST ...?jax=zb` 仍返回 `headers` + `rows` + `page`；`__HeadersConfig=[]`、`__ListViewUiInfo={}` 仍被接受
- [ ] `POST /v1/mobile/salesmanage/product/billlist.asp` 返回 `body.source.table.rows`
- [ ] `POST /v1/openapi/sales/contract/detail` 返回合同详情（用一张真实合同的 ord）

## 9. 2026-12-09 升级后复验记录

测试实例已升级；本节记录升级后的真实调用结果，作为下一次升级的对照基线。复验使用网关自身
`GET /v1/raw`、本地构建的二进制与真实账号，只读接口直接调用；写接口在测试实例新建了自己的
测试合同（`ord=65`，明细行 `Id=97`），未改动他人数据。

### 9.1 端点 × 结论

| 端点 | 请求要点 | 期望 / 实际 | 结论 |
| --- | --- | --- | --- |
| `GET /healthz` | 无参数 | 版本、`session.phase=logged_in`；实际一致 | 通过 |
| `GET /v1/session` | 无参数 | 返回登录阶段与次数；实际 `logged_in` | 通过 |
| `POST /v1/session/login` | 空 POST | 两步登录成功、Cookie 复用；实际 `login_count` 递增 | 通过 |
| `GET /v1/price-schemes` | 需先刷新 | 返回镜像方案数与有效期；实际 9 条 | 通过 |
| `GET /v1/price-schemes/{id}` | 3–12 | `EffectTime`、客户、商品、单位、价格与页面一致；实际全部可解析 | 通过 |
| `GET /v1/price-schemes/lookup` | `customer_id=4787&product_id=2139&unit_id=368` | `found=true`、`price_e4=530000`；实际一致；单位不匹配 `found=false`；缺参/非数字 400；不存在方案 404 | 通过 |
| `POST /v1/price-schemes/refresh` | 显式 Id 与旧配置 `ZB_SCHEME_SCAN_MAX_ID=50` 历史样本 | 历史枚举路径全量成功才替换镜像；当前默认实现改由客户价格策略列表分页提供 Id | 历史结论 |
| `POST /v1/contracts/{ord}/detail-fields` | 新建 `ord=65` 后按行 `Id=97` 写 4102 与其它列 | 保存成功并可回读；实际 4102 `促销→赠送`，`num1/4088/4089/4090/4091/4092/4093` 均回读一致；未知列只进 `notes`；空行/不存在行 Id 均 400；非法 4102 或带 `source.options` 的 `fields` 值由网关按修改页选项拒绝；缺 options 时写 notes | 通过（含修复） |
| `GET /v1/fields/{dbname}/options` | 4102、3974、4088、invoiceType、未知字段 | 从合同添加页整页解析；实际 4102 9 项、3974 5 项、4088 5 项、invoiceType 18 项；未知字段与非下拉（`remark`）404 | 通过 |
| `GET /v1/logistics-companies` | `refresh=1`、`enabled_only=1`、缓存命中各一次 | 387 行、`enabled_count=41`、手动 4、未对接 372、无后缀 11；`refresh=1` 约 0.27s，缓存命中约 5ms；断开上游后 `refresh=1` 返回 `stale=true` 且 `fetched_at` 不变 | 通过 |
| `GET /v1/raw` | `/SYSN/view/sales/contract/contract.ashx?view=Add|Modify` | 原样返回页面；实际 Add 160295 字节、Modify 158364 字节 | 通过 |
| `ANY /v1/openapi/{path}` | 合同 `add`、`detail`、合同列表 | 注入网关 token；实际 `contract/add` 成功、`detail` 可回读 | 通过 |
| `ANY /v1/mobile/{path}` | 合同 `billlist` / `contractlist` | 网关 token 注入后 `header.status=0`；调用方自带 session 时按调用方身份转发 | 通过 |

### 9.2 升级带来的行为变化

- **旧版本会话被明确拒绝**：移动端携带旧会话时返回
  `{"header":{"status":2,"message":"系统已升级，会话凭证版本过低，请退出后，重新输入账号密码登录进入。"}}`。
  网关原先的失效匹配只有 `需要登录 / 会话已失效 / session无效 / session expired /
  token无效 / token expired / token失效 / Code:400+登录`，这条消息不在其中，会被当成普通业务
  响应。现在 `src/upstream.rs` 提取共享常量 `SESSION_VERSION_REJECTED`：OpenAPI token 判定与
  移动端统一谓词 `auth_rejected` 都覆盖它，移动端调用点只保留这一个谓词。
  **范围限定**：这条短语只用于 OpenAPI token 与移动端 session；Web 页面被踢回登录页仍由
  `looks_like_login`（HTML + 登录脚本标记）判断，不走这两个谓词。调用方自带的 session 仍由
  调用方负责重登，网关不替调用方换身份。
- **合同添加页新增空选项**：4102 业务类型、3974 运费承担方式、4088 运费支付方式的首项都是
  `{"n":"","v":""}`，所以接口返回的选项数量比旧文档多 1。`/v1/fields` 按页面原样返回，
  调用方应过滤空值（`erp-sales-ordering` 已过滤）。
- **智邦保存接口不再校验下拉值**：旧笔记假设非法业务类型会被智邦拒绝；实测把 `ABC`、
  `正常 `、`正常,赠送`、`x` 写入 4102 都返回保存成功，详情回读也是这些值。网关已在
  `src/contracts.rs` 按修改页 `source.options` 做白名单校验：`business_type` 与本次请求里
  带 `source.options` 的 `fields` 列都在校验范围内，非法值返回 `bad_request` 并列出该列可选值；
  没有 `source.options` 的列仍按原文本透传。修改页没有**可保存**的业务类型列（表头缺失或
  `cansave=false`）时，带非空 `business_type` 返回 `bad_request`，文案统一写「没有业务类型列」
  （`cansave=false` 也会这样报，排障时不要据此断言页面完全没这个字段）；不带则跳过校验，
  并在 `report.notes` 写明「没有业务类型列」。表头存在但 `source.options` 全空时，带非空
  `business_type` 按原文透传，并
  `tracing::warn!` + 写入 `report.notes`；不带则不提示。行级省略 `business_type` 才取顶层
  默认值，显式空串/纯空白保持页面原值。
- **4089 优惠政策不再是下拉**：添加页里该字段现在是 `uitype=textbox`、没有 `source.options`，
  因此 `GET /v1/fields/sysIcusIInheritIdIidI4089/options` 返回 404 `field_not_found` 是预期行为；
  这是实例字段配置变化，不是网关解析失效。写入仍可按文本值补写。
- **新增价格方案 Id**：扫描 1–50 得到 3、4、5、6、7、9、10、11、12 共 9 条；只配置
  使用 `ZB_SCHEME_IDS` 白名单的部署需要把新 Id 加进配置，否则镜像不会包含它们；默认列表分页路径不需维护 Id 白名单。
- 新方案的商品价格单元格是 JSON 小数（如 `53.0`），`price` 字符串会原样是 `"53.0"`，
  `price_e4` 仍为 `530000`；取价方应使用 `price_e4`，不要用字符串相等比较。
- **物流公司列表走 `?jax=zb` 回调**：`ExpressCompany.ashx` 的 HTML 里没有列表数据，隐藏域
  `__viewstate_lvw_MainList` 也不在源码里（由脚本从 `listview.viewstate` 生成）。协议与参数表见
  §3.6；列顺序随 `pagesize` 变化，必须按 `headers[].dbname` 取值。`__SearchRecordID` 可省略，
  `recordcount` 第一页传 0 即可。该端点本次首次接入网关（`GET /v1/logistics-companies`）。
- `EffectTime`、`uistate=modify`、`savetimestamp`、`b_f_sv_contractlist` 控制字符表格均未变化。

### 9.3 客户列表畸形 JSON 兼容

2026-12-19 生产只读复现：移动端客户列表第 3 页返回 HTTP 200、text/html，响应 JSON 字符串值中含未转义 TAB，JSON 解码失败；第 1、2 页为有效 JSON。Bridge 仅对客户列表路径做兼容：原文有效 JSON 时规范 Content-Type 为 application/json；原文解码失败时，只转义 JSON 字符串内原始控制字符，并再次要求严格 JSON 解码通过。登录页、结构损坏及仍不可解析的响应保持原样，不伪装成成功。其它移动端接口不受影响。

回归覆盖原始 TAB/换行、非 JSON 登录页、非法结构以及其它移动端路径。

### 9.4 下次升级的最小回归命令

```bash
# 登录 + 方案 + 字段选项
curl -s -X POST localhost:8099/v1/session/login
curl -s -X POST localhost:8099/v1/price-schemes/refresh
curl -s 'localhost:8099/v1/price-schemes/lookup?customer_id=4787&product_id=2139&unit_id=368'
curl -s 'localhost:8099/v1/fields/sysIcusIInheritIdIidI4102/options?refresh=1'
curl -s 'localhost:8099/v1/logistics-companies?refresh=1'
# 合同写：先用 OpenAPI 新建自己的测试合同，再用 detail-fields 写一行并回读
```

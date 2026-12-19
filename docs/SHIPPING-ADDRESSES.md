# 客户收货地址与合同收货地址：证据边界与验收清单

## 普通构建只读验收

`cargo build --release --locked` 无需模拟特性。沿用已授权的 `ZB_WEB_USER` 和 `ZB_WEB_PASSWORD`，配置 `ZB_ACCESS_TOKEN`、`ZB_SHIPPING_ADDRESSES_ENABLED=1`，保持 `ZB_SHIPPING_ADDRESS_WRITE_ENABLED=0`。仅授权开单服务访问，调用方需先校验客户权限。列表依赖上游按 `company` 过滤。双客样本已核对 2/0，缺少独立归属列，不能据此自动设址。合同地址读写仍关闭。下文旧版禁用结论以本节和 [API.md](API.md) 为准。

在可信主机预置 `BRIDGE_URL`、`ZB_ACCESS_TOKEN` 和两名已授权样本客户的数字键 `CUSTOMER_A`、`CUSTOMER_B`，关闭 shell 跟踪。串行只读验收仅输出状态和计数。

```bash
set -eo pipefail
bridge_read() {
  printf 'Authorization: Bearer %s\n' "$ZB_ACCESS_TOKEN" | curl -fsS -H @- "$BRIDGE_URL$1"
}
bridge_read /v1/contracts/capabilities | jq -e '.shipping | .list == true and .read == false and .write_guard == "none"'
for customer in "$CUSTOMER_A" "$CUSTOMER_B"; do
  bridge_read "/v1/customers/$customer/shipping-addresses" | jq -e --arg id "$customer" '
    select(.ok == true and (.customer_id|tostring) == $id and (.addresses|type) == "array") |
    .addresses | select(all(.[]; (.address_id|length)>0 and (.address_version|length)>0)) | length'
done
```

## 1. 当前状态（重要）

### 2026-12-19 复读误拒：Modify 页每读必变的 TimeStamp 令牌

实机只读诊断（Ord=132）：两次只读复读 Modify 页构建的整单表单不一致（首差异键
`b_f_sv_TimeStamp`）、跨页稳定投影一致，独立只读 GET 确认业务未变。根因：Modify 页根
`savetimestamp` 与叶字段 `TimeStamp`（已实测页面模型 uitype 为 textbox，DOM 是同名文本输入框）
都是每次读取都重新生成的服务端动态令牌；`Bill.getBillData` 会把叶值序列化提交，
旧版复读对账把它们当业务差异，正式改址必然误拒 409（`reconcile_form_snapshot`）。修复：
复读对账只忽略这两个键（键名 trim + 忽略大小写），其余任何键的值或形状差异（含明细/物流
网格单元格）仍拒绝；正式幂等命中与复读对账不再对两个 Modify 页做整树比较（每读必变令牌
与易变布局必然误拒），非地址业务一致性由「两页各自对 `expected_contract_version` 的跨页
稳定投影校验 + 表单对账」保证；提交表单带第二次读取的最新令牌（对齐浏览器保存语义，见
[REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md) §3.7），绝不删除、不用旧值。模拟器协议
不变。回环 `manual_address.py` 开启每读必变令牌（`volatile_modify_tokens`）验证：正式写
放行、提交最新根/叶令牌、remark 在两次复读之间变化仍 409 零提交。2026-12-19 测试实例
E2E 对专用合同只成功保存一次，API `200 confirmed`，读后五字段与目标地址匹配；测试还确认
同一叶字段页面模型为 `textbox`，旧门禁误拒后按 DOM 和 `Bill.getBillData` 证据修正。验证：
`cargo fmt --check`、`cargo test --locked`（263 项）、正式/模拟器 clippy、模拟器测试均通过。

### 2026-12-18 跨页字段比对与正式 GET→PUT 冲突修复

生产 v2.0.13 只读证据（Ord=132 测试合同）证实：连续两次
`GET /v1/contracts/132/shipping-address` 的 `contract_version`/`address_revision` 稳定
（`shipping_address=null`），但 `PUT .../shipping-address/manual` 返回 `409 state_conflict`
（`validation_stage=pre_write_contract_version`）。根因是 GET 读 ContractDetails、PUT 写前校验读
`view=Modify`，而旧版合同摘要把「仅 Details 页存在的 6 个状态字段」的存在性纳入哈希，两页摘要
必然不同。同轮 `/v1/raw` 比对结论（共有业务字段清单、CKAccModel 差异、uitype 形态差异）见
[REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md) §3.7。修复后 `contract_version` 改为跨页稳定
业务字段白名单投影；正式提交后回读改用同一投影比较；正式待核摘要绑定目标地址、可被只读 GET
重算核销，不再永久锁死；提交确认不再要求正文恰为 `保存成功`。正式写门禁（
`ZB_SHIPPING_ADDRESS_WRITE_ENABLED=1` + 合同读取 + 列表 + 合同账号）保持 PR #22 语义不变。

### 2026-12-18 v2.0.15 人工设址 502（分组容器 dbname）与修复

生产 v2.0.15（专用 Ord=132 / 客户 4787）人工设址 PUT 在任何保存 POST 之前返回
502（`upstream_error`，`整单表单无法无损保留：分组有独立值或字段名`）。根因：Modify 页
`groups[].fields[]` 存在自带 `dbname` 的分组容器（如 `companydiv`），旧版
`preserve::Layout::fields` 把「分组带 dbname」当作无法还原而直接拒绝。修复（PR #27，已合入
main）：分组 `dbname` 是布局元数据，递归提交其 `children[]` 子字段，不提交分组名本身；
分组自身带 `value` 时按独立字段与子字段一并保留。本 PR 补齐严格拒绝边界回归：父值无法
无损还原（对象/null/控制符/畸形或带关联包装）、父值分组缺 dbname、子字段与表头重名
仍在保存前拒绝。页面结构结论同步记入
[REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md) §3.7。验证：`cargo test --locked`
（含 PR #27 回归 `contract_form_retains_named_groups_and_their_children` 与新增
`contract_form_named_groups_keep_strict_rejections_beyond_parent_values`）全部通过；
真实 ERP 未重试（保持 2.0.15 在线，未新增任何上游访问）。

### 2026-12-18 第二轮 502：叶控件缺 value 与浏览器取值规则

PR #27/#28 合入后，人工设址 PUT 仍会在任何保存 POST 之前返回 502（`upstream_error`，
`整单表单无法无损保留：字段值无法无损还原`）。对生产 Modify 页（Ord=132）做只读观察
（未再次写入、未触发保存），并在真实 Modify DOM 直接只读运行 `Bill.getBillData` 核对：
表头叶控件存在缺 `value` 的形态，实际取值规则为——普通 `textbox`/`hiddenbox`/
`intbox`/`editorbox` 缺 `value` 时 DOM 控件 `value=""`（`defvalue` 不代替 `value`）；
`textlabel` 提交渲染后的 `label.innerHTML`，其初始化来源是 `defvalue`，实测 `slectBzHl`
页面 `value` 与实际提交值不同、`value` 不参与提交；`nullspace` 是布局占位、`button` 是
页面按钮控件，均不出现在 `Bill.getBillData`。修复：`preserve::leaf_text` 按上述规则重建
（四种输入控件缺 value →
`""`；textlabel → 仅非空 `defvalue`；缺/null/空串 `defvalue` 无法确定 innerHTML，按
`reason=defvalue-absent/defvalue-null/defvalue-empty` 拒绝，不猜 `""` 也不用页面
value；nullspace/button
跳过不提交），显式 null、未知/缺失 uitype、对象/浮点值、控制符、畸形包装仍在保存前拒绝，
拒绝信息只携带 dbname/uitype/reason、不含字段值。取值规则与未验边界同步记入
[REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md) §3.7；回归严格按可见模型语义建合成夹具
（slectBzHl 页面 value="0"、defvalue="0.5"、提交 "0.5"，无 PII），覆盖真实形态、
null/缺值类型边界与 textlabel。未访问真实 ERP、未重试 Ord=132、未读取合同
126/127。验证：`cargo fmt --check`、`cargo test --locked`（241 项全部通过）、
`cargo clippy --all-targets --locked -- -D warnings` 无告警。

### 2026-12-17 双客列表复核及正式启用条件

独立测试身份串行打开两客的正常收货地址选择页。首客两条不同正整数行键，收件人、手机、座机、完整地址、邮编齐全，两次刷新逐键一致。次客两次刷新均为空。首客浏览器模型 14 列，未见客户归属列。协调者用 `1abf5b46` 本机原生只读候选和独立测试身份访问正式实例，按独立网页样本核验 2/0，行键和五项全匹配。未验证正式网关路由、服务身份或合同详情。以下较早的单客记录保留作历史证据。

后续正常界面按收件人和手机检索，两条样本均唯一命中，管理页 `id` 对齐选择页，数字 `Company` 为目标客户，`Customer` 有值且 `Supplier` 为空。`AreaId` 与 `areaId` 严格相等，收件人、手机、座机和邮编一致。两页完整地址都以选择页原始 `address` 结尾，地区前缀不同。显示文本与各自原值相符，未见 HTML 包装。`Cateadd` 是数字。未证明可按地址主键直接查询，未证明键空间和地区前缀映射。保留选择页 `AllAddress` 原值，不拼接或删改地区。

`python3 -B tools/shipping-loopback/address_evidence.py` 从标准输入读取独立的页面字段投影，`customers` 为两客整数键，`selection` 为按两客顺序排列的两个行数组，`management` 为对应管理行数组。字段和合成反例见同目录 `test_address_evidence.py`。仅前缀不同也以 `prefix_unverified` 非零退出。完整相符时 `fields_match_only` 只表示输入字段相符，不能验证分页、空客权限或授权正式读写。该工具不请求上游。

可用 `management_callbacks` 替代 `management`，传入每次独立检索的 `headers/rows/page` 结构。仅接受首个且唯一页、页容量 10、唯一记录，按 `headers[].dbname` 解析。仅限受控内存管道，不落盘页面。此适配不主动发送现场请求。

下一次授权只读验证按以下顺序执行。

1. 收货信息管理的检索和分页已核实，见 [回调记录](REVERSE-ENGINEERING.md)。仍需对照选择页回调中的 `address/areaId`，确认独立详细地址或可核实的地区层级映射。以另一非空客户交叉核对，引入同名或同五项反例。需厂商字段说明或明确的同源查看链接证明键空间一致。不得进入添加或修改页验证。
2. 若有独立来源，按每行主键验证唯一客户和类型，缺失、重复、供应商、混客、分页不完整都拒绝整批。空列表也要区分权限不足与确实为空。若无此来源，须取得服务端按客户强制过滤及权限语义的可信说明，并由维护者评审能否据此替代逐行核验。两客 2/0 不能证明此保证。
3. 用拟上线读取权限重复两非空客和空客，确认换客后无缓存串用、分页完整、越权明确拒绝，再在隔离环境验正式 GET 路由及失败语义。此前保持正式读取关闭。

### 单张授权合同的证据采集顺序

正式「销售 → 合同管理 → 合同设置 → 合同策略控制」已选“审批通过后不允许修改”。一张 OpenAPI 新增样本在“无需审批”且可编辑时经 Web 整单选址、补物流并送审成功。不能把这条路径外推到待审或已通过的合同。收货信息管理维护地址档案，尚无证据证明它能变更已建合同。操作日志可见列没有请求流水和合同主键，无法将一次新增与后查结果原子关联。

**补全表单核对**

隔离 `--serve --string-lines` 在新增的直接 `Data` 中保留 `Ord/CompanyId/HTId/HTID/CompanyName`，另给 `contract_version` 和 `initial_freight`。逐行在默认值生成前记录 4091 是否传入，按上游新分配的规范字符串 `Id` 冻结 `source/value`。省略为 `system`，显式字符串（含 `"0"`）为 `explicit`，`unknown` 或缺失没有默认零证据。仅同一合同、客户、编号和创建版本，完整唯一行键集合与原始运费字符串逐一相符时，才可认定 `system` 且 `value="0"` 的行为系统默认零。换版后不得从详情刷新创建基线。普通回环与正式接口不新增此承诺。

| 项目 | 既有证据与隔离边界 |
| --- | --- |
| 详情行 | 已审批样本的 `Id` 是字符串，4102、4023 是非空字符串，4089、4090 是空字符串，4091 是字符串零。仅证明一次回读类型，不能推断新增默认值。`--serve --string-lines` 让模拟上游在新增省略五项时提供同型值。 |
| 表头与控制参数 | 补全复用修改页 `build_save_form`。保留 `b_f_sv_*` 表头，`__cmdtag=__cmd_change`、`__tempbillord=0`、`__billsavetimestamp`、`__msgid=SysBillSave`、`__ajaxsign=1`。时间戳不证明服务端原子校验。 |
| 明细与附表 | 按 `cansave` 和 `dbname` 原序生成列，表格字段分隔为 `01 03`，行分隔为 `02 04`（十六进制）。按行键和选项校验，严格重建结果与既有表单逐项对照，任何丢列或值差异都拒绝。 |
| 地址 | 已见添加/详情/修改页仅 `addressId/receiver/Areaid` 可保存；2026-12-18 真实 Modify 页只读运行 `Bill.getBillData` 实测：浏览器提交的 `b_f_sv_addresslist` 同样按这三列序列化（空白行实测 35 字符恰等于三列形态，8 列表头本身 76 字符），网关 `preserve::form` 与浏览器一致，不按页面网格 8 列展开。选址后页面模型是完整 8 列（addressId 数字、receiver linkbox 空 fieldvalue+title），只是网格模型不进入提交；第四轮实测（保存重开后 Bill.getBillData）确认提交行为：receiver 单元格是空串（隐藏 input fieldvalue，显示名不提交，服务端按 addressId 派生收件人），Areaid 提交真实地区键。网关正式路径自本起提交空串 receiver，不再写收件人姓名。真实保存请求带 `__uilayout`，但服务端可省略（生产明细写入已证明），网关不发送。合成表全列可保存，仅选址时替换 `b_f_sv_addresslist`。`__customer/__address/__address_version/__completion/__commit_version` 仅属模拟协议。 |

最小现场取证须另获授权。限一张无需审批且允许修改的专用空址单，先核对同版详情、五项原值和锁基线。由正常页面一次选址和补齐目标行，比较选址前后 `receiver` 的 linkbox、地址来源键、地区键、可保存列及最终表单的字段名与类型。仅在允许提交及送审时单次保存，区分保存响应与审批指派，记录版本冲突语义是否有独立依据。退出后核锁释放、独立回读整单、地址五项、审批和下游变化。只留脱敏结构，不保存表单正文。无锁或条件保护证据时正式写入继续关闭。

Web 合同添加页提供收件人、手机、固定电话、地址、邮编、备注和逐行物流。`addressId`、`AllAddress`、`DeliveryRemark` 是页面模型字段，`sysIcusIInheritIdIidI4023` 在 Web 新增后可回读。未证实 `sale/contract/add` 接受同名收货字段或持久化逐行物流，不能从详情 `addresslist` 或回环 `contractList` 推导新增请求格式。

Web 零元样本先点主表保存，再在同一流程的弹窗选人并确认送审。此时 `SpStatus` 为字符串“待审批”，`CurSp` 为指定本人，审批轨迹零条，修改入口可见，未验证此时能否保存。后续独立审批仅确认一次，按编号唯一查回，Web 数字主键与审批前一致，新增本人通过轨迹一条，修改入口不再可见。退出网页后单次 OpenAPI 详情与 Web 均显示 `SpStatus` 为字符串“审批通过”、`CurSp` 为空字符串，地址零行，单行 `4023` 未变，`4093/4103/4091/4955/4962` 原键均为字符串零，OpenAPI `FkDays` 也为字符串零。执行视图仍为八行，可见计划和实际下游列表均未新增。OpenAPI `Htid` 一致但缺 `Data.ord` 和 `CompanyId`，不可据此认领创建或开放写入。

最小一次 Web 新增方案需先获明确授权。事先由管理员确认禁止履约、通知边界及审批候选，准备唯一编号、一个虚构商品、数量一、含税单价与金额零。**新增时留空收货地址，逐行填齐物流 `4023`**。新增前记录操作时间和审计基线。只按一次保存，若出现审批选择，确认人员、是否已落单及授权范围后才允许最终确认一次。分别记录直接响应主键字段、原生跳转目标主键与后续查询所得主键的来源，不保留原文、凭据或完整页面。仅跳转或后查有键时标为直接回执缺失。只有创建绑定验证通过、空址和审批状态符合条件且写入保护已验证并获授权后，才由 Bridge 选址。正式写入目前关闭，不手工代填。用同次审计查提交与释放时间，若新增没有编辑锁，标为未观测，不为取证再开编辑或再建单。

下列步骤供后续单独授权，当前只做离线验证。已有合同仅可复核历史回执、审计和现状，不能重建缺失的原始回执或重演提交。

1. 先确认新增渠道是否同步返回与本次请求绑定的合同主键，或厂商是否提供请求号到合同主键的唯一查询。已知 OpenAPI `Data=null` 不满足要求。若另获一次人工建单授权，使用唯一编号、隔离商品和禁止履约的样本，记录正常页面一次保存的原生响应、跳转所带主键及对应创建审计，仅保留脱敏字段。缺主键时停止自动链路，仅人工对账，不按编号认领或再建。Web 回执只证明该 Web 渠道。
2. 在打开详情或修改页前，由管理员用既有审计或厂商资料明确锁的获取、续期、覆盖范围和释放条件。缺证时不打开可能加锁的页面。获授权后记录同单打开前、打开后、提交或取消关闭后及超时后的锁持有人与释放事件。正常释放和超时互斥的场景用历史审计补齐，不能用一次成功推断异常释放或排他性。
3. 冻结账套、操作者、合同主键、编号、客户主键、整单版本、空址和完整明细。逐行确认唯一 `Id`、物流 `4023`、金额与其他必填项。仅在明确允许进入候选窗口且不会提前保存时，核对流程节点、单审方式、启用候选的人员键和授权人。提交前再次核对，节点、版本、已在审批或候选变化均停止。`python3 -B tools/shipping-loopback/approval_evidence.py --self-test` 验证离线拒绝条件。候选相符仍不授权写入。
4. 仅有独立最终提交授权时，人工在正常界面一次确认，记录最终保存和送审是否分为多次请求、各自回执及审计结果。超时、跳转不明、部分成功只对账。独立读取同单，核对提交版本、地址键和五项、备注、审批状态及当前审批人、逐行明细和整单其他差异，并检查通知和履约副作用，不代批。未证明原子条件更新或等效排他锁、来源版本及提交版本绑定时，自动写入继续关闭。

### 2026-12-17 单客户验证（更新下方早期记录）

- 正式网关 2.0.6 移动客户档案按主键和全名唯一命中，详情只有普通地址。未声明设址能力，列表 GET 返回 404 空体。
- 授权 Web 测试身份在该客户的收货人候选列表查重，0 条起步，分两次添加虚构地址，均未勾默认。保存窗口关闭时客户端超时，仅查回，依次为 1 条和 2 条。刷新后两条主键稳定且不同，五项匹配。浏览器加载后模型含 14 列，`id` 是正整数，页码 1、页容量 10、总页数 1、总数 2。`IsTelDefault` 隐藏且两行均为空串。
- 退出网页后，以同一专用测试身份重新正常登录。临时只读候选仅在本机回环提供固定客户的 GET，用 Bridge 会话、列表表单和解析函数读取一次列表，不提供修改或转发路由。壳 `MainList/keyfield=id`，`?jax=zb` 回调 HTTP 200，12 列，`id` 在首列，有 `IsTelDefault`，`pageindex=1/pagesize=500/pagecount=1/recordcount=2`。主键和五项的逐行内存摘要与网页相符。临时入口不随 PR 发布，未验证正式进程 GET 成功路径。只验证了一个客户，不能证明服务端隔离。
- 正式合同添加页选定该客户后两条均可见。选择第二条，未保存模型 `addressId` 等于列表 `id`，`receiver.links[0].title` 为收件人，`fieldvalue` 为空，`mobile/phone/AllAddress/zip/DeliveryRemark` 与列表一致，`Areaid` 仍为字符串零。这里只证明选择器填充，不据此解析持久化行或自动写入备注。
- 未保存的另一张表单按精确编码可选一行虚拟测试商品，销售单位公斤，数量 1、含税单价 0，表头和明细显示零金额。网页有自动审批和消息相关标志，默认收款计划自动生成、开票自动、预生产手动。这张网页表单未提交。后续单独授权的正式建单情况见下。

### 2026-12-17 专用零元合同与审批边界

- 正式 Bridge 通过移动列表按唯一测试编号两次查重为空，OpenAPI 留空地址只新增一次。回执 `Code=200, Data=null`。同号重查唯一一行，详情的编号、测试标题、商品编码、公斤单位、数量 1、零金额吻合。授权 Web 专用账号另核对详情根 `ord`、唯一 `Company` 主键和客户全名，修改页再次核对商品主键。人工对账不能补出请求绑定的 `Data.Ord`，自动客户端仍应在创建前拒绝缺少归属保证的路径。
- 详情显示无需审批、生效执行中，出库与发货状态均显示完毕，但出库、发货、物流、预收款、实际收款、开票和预生产计划等关联列表均为空，执行视图有 8 行。状态文字不能证明实物动作，也未核实外部通知。未主动出库、发货、收款或开票。
- 正式 Bridge 合同地址 GET 返回 404 空体。Web 修改页空行 `addressId=0`，收货人显示名为空。选乙后主键、五项与备注均匹配；仅 `addressId/receiver/Areaid` 标记可保存。页面保存校验拒绝空白的明细物流公司 `4023`，Bridge 重新读取整份详情 `Data` 与原值深比较相同，独立网页详情仍空。
- 重开原单，复核主客和空地址，两次读取整单一致。仅在空白 `4023` 文本框中输入虚构的禁发货提示后，保存要求选择审批人。首项预选不能证明已配置默认人员，未见专用测试人或暂存入口。取消窗口后重新核对，Bridge 整单无差异，网页重开物流和地址仍空。未指派审批或提交修改。
- 后续授权核实首项为空白。合同修改、审批、改审的个人权限与流程候选资格分开控制。管理员按授权将专用测试人员和合同保存人员加入命中的默认财务单审节点，重开确认原候选保留。读取账号没有加入。切换身份后曾遇到修改锁，等待后正常刷新才可编辑。
- **后续 Web 单次提交**。专用测试人员确认本人唯一可选，选第二条地址，补必填虚构物流说明，指定本人并提交。Bridge OpenAPI 详情与独立网页均读到同一地址主键、收货人、手机、座机、完整地址、邮编和配送备注。网页收件人取 `receiver.links[0].title`，OpenAPI 地址行还有 `Areaid` 与来源地区键按文本相符。审批待处理，未代批。未手动发送通知，未发现新增发货、出库、物流、收款或开票记录。未验证审批后的值及外部通知。

#### 前后差异的证据边界

先前仅保留整份 `Data` 深比较的差异键和部分后值。前值未保留的字段无法判断原键是否存在、是否空值、类型及是否曾有非零金额。下表不得作为归一化白名单。

| 字段 | 原始证据及结论 |
| --- | --- |
| `Data.FkDays` | 后值显示 `0`，当时经字符串转换判断数字，未区分 JSON 数字与字符串。前值未知。 |
| `contractlist[0].sysIcusIInheritIdIidI` 加后缀 `4093/4103/4091/4955/4962` | 依次为合计返利、实收金额、合计运费、优惠后单价计算用、优惠后总价计算。OpenAPI 后值均为字符串 `"0"`，Web 模型均为数字，转文本长度为 1。五项前值均未知，不能认定原为空或实际丢值。 |
| `Intro2` | 后值去标签、HTML 反转义并 trim 后与创建请求备注一致。未单独记录各步骤和前值，无法区分标签、实体或空白差异。 |
| `SpStatus/CurSp` | 状态字符串从无需审批变为待审批，当前审批人后值为指定本人，前值未知。`approveGraph/approveLog` 有变，`Changelist` 空数组变为一条。 |
| `addresslist`、明细 `4023` | 地址空数组变一行，物流后值为预期虚构文本。原网页物流框为空，未保留 OpenAPI 的原始值类型。 |

#### 后续独立只读观察与新样本要求

后一次查询中 `FkDays` 为字符串 `"0"`，`Intro2` 去 HTML 标签即与原请求文本相等。同一行 `4091/4093/4103` 仍是字符串 `"0"`，但按原键读取 `4955/4962` 时使用了将缺键和 JSON `null` 合并的取值方法。**现有记录无法确定这两项是否缺失、返回空值或存在别名**，首次回读结论仅适用于当次。网页数字显示及计算公式都不能证明 OpenAPI 缺键等价于零。新只读核对接口逐行分别保留原键类型和异名线索。下一份授权样本须同一时点、同一行键对比 OpenAPI 实际键集合及类型、Web `headers[].dbname` 和原始单元格；没有已验证等效来源时拒绝继续。

后续单次授权 Web Add 查回唯一空地址单，初查待审批，后经单独授权审批通过。最终脚本响应未证明直接主键绑定，详见 [逆向笔记](REVERSE-ENGINEERING.md)。已有 `SysBillSave`、`__cmd_change` 属于修改路径，不能据此推定新增会直接回传主键。无可信绑定或丢应答则只读对账，不重建。若列表回调有显式 `Company`、`CompanyId` 或 `CustomerId` 列（同时出现多列即使同值也拒绝），逐行核对唯一正整数或规范数字字符串；无列时正式列表继续关闭。

#### Bridge 保存身份的缺口

单次新增取证分三处记录。提交前按 `headers[].dbname` 核对每行 `sysIcusIInheritIdIidI4023` 和空 `addresslist`。最终提交仅记录渠道、请求次数、HTTP 状态、是否跳转以及直接响应主键的原始路径和类型。校验弹窗、候选控件 `newApprovers_0`、页面跳转和事后查询分别记录。独立详情再查 `ord`、`Htid`、客户键、逐行 `Id` 和物流、`SpStatus/CurSp`。没有字段时明确记缺失。不能保证这三类证据同时出现在一次响应内。

`python3 -B tools/shipping-loopback/create_evidence.py` 仅离线接收 JSON，格式见同目录 `test_create_evidence.py`。`body` 须是最终直接响应对象，保留重复键检测，勿把页面脚本或跳转参数改写成 JSON 回执。只输出脱敏分类。`candidate_only` 仅说明符合合成 OpenAPI 候选结构，不证明创建归属。正式已见的 `Data=null` 在其他信封字段通过检查时返回 `missing_direct_ord`。Web Add 实测返回非 JSON `ajaxscript`，未证实直接主键。所有分类均禁止自动写入和重试。

本次由 Web 测试身份提交，Bridge 只用于创建和对账。`ZB_SAVE_USER` 具备候选资格不证明其可替指定人员提交。现有 PUT 仅接收客户、地址标识和版本，`build_shipping_form` 不处理审批弹窗或候选选择。真实页只允许保存三个地址列，不能据此承诺五字段快照。生产门禁保持关闭，禁止通用路径自动补物流、指派或绕过审批。

后续独立授权的隔离验证需用保存账号正常登录，先只读核对专用可编辑单、唯一客户及审批节点，确认授权目标在实时下拉框 `newApprovers_0` 唯一存在。需保留类型化前值与缺键标记，验证锁及释放、审批提交协议、必要的非地址字段和原子条件更新。仅在这些前提具备时由授权账号单次提交，用独立详情核对主键、五项、备注、整单和审批人。不得重用当前待审批单验证写入。

保存身份的接口验收仍需以下证据。

1. 正式 `sale/contract/add` 已验路径按名称创建，已见 `Data=null`。未证实有返回主键的开关或服务端唯一约束的请求字段。需上游提供可信创建主键或同等请求关联凭证，再核对唯一列表记录、详情编号和主客户。不得用同名或同号搜索替代回执。
2. 合同修改页必须核对实际操作者、可编辑状态、主客户和空地址，获取本次单据适用的审批阶段及人员键。Web 选人框只证明交互入口，尚缺候选查询的请求和响应、阶段与员工键的提交字段、过期及重复选择的拒绝语义。不可硬编码员工、按姓名猜测或借用其他身份。
3. 需核对保存前校验与最终提交是否为不同请求、哪个请求真正写入、地址主键是否带出选中时五项及备注，能否保持其他字段原值；明确必填物流由业务调用方合法提供。提交后独立详情必须验证当前审批人及状态、关联键、地址和整单差异。现有模拟 PUT 不允许审批变化，不能直接用于这个流程。

离线 `python3 tools/shipping-loopback/approval_evidence.py --self-test` 覆盖指定操作者与审批人分离、节点及候选变化、姓名相同但键不符、物流缺项和待审拦截。直接运行从标准输入读取脱敏 JSON，`target` 为 `ord/customer_id/number/operator_id/approver_id`，`observations` 为两次页面观察，字段示例见脚本 `self_test`。这是本地核对格式，不是智邦请求体。只接受单一单审节点、唯一可选的指定员工键、空址、每行物流齐全和两次观察完全一致，成功只返回 `candidate_observed_only`，绝不发送请求或授予写权限。

### 隔离财审客户端复验

回环 `review117` 使用非空合成口令及 16 位串号，登录成功 `header.status` 为整数 0 且会话非空，未知身份或空口令返回非零且不含会话。开单 `c0eb2fa` 独立财审登录 200，客户 7、8 各一留空单和一选址单。四单审批均在归属预检返回 409，选址还缺协议与排他条件，全部待审，无合同新增、订单事件或返利。合成回执验证要求列表兼容 `ord` 若存在必须为整数且等于 `Id`，拒绝 `49.0`。

### 早期只读记录与门禁

- 2026-12-16 已通过现有生产网关做过**严格只读抽查**（单并发、未新增登录或重登、未写入、
  未打开 `view=Modify`、未触发履约/财务动作，临时原始页面解析后已删除）：
  - 客户收货地址来源已纠正为 `sendaddresslist.ashx?company={customer_id}`，不是
    「收货信息管理」页 `ReceiveGoodsList.ashx`；
  - 合同添加/详情页 `addresslist` 网格的真实列、空白行哨兵与 `cansave` 已核对；
  - 只读 OpenAPI 合同详情与移动端合同列表已抽查：未提供可替代的客户收货地址列表，
    且 OpenAPI 合同详情不返回客户 ID。
- 已运行验证：离线单元测试 + 本地假上游 HTTP 路由测试（合成页面、合成行主键）、
  可执行隔离回环自测（`tools/shipping-loopback/loopback.py`，使用 `--features shipping-simulator`
  构建的隔离二进制 + 本机假智邦），以及上述生产只读页面抽查。
- **仍未验证**：`sendaddresslist.ashx` 的多页和空回调、
  默认标记/客户过滤；非空合同 `addresslist` 的单元格形态；合同详情页的加锁与释放语义；
  任何真实写入、审批/通知/履约影响。
- **真实进程的硬限制**：
  - `PUT /v1/contracts/{ord}/shipping-address` 只可能在测试专用离线模拟器里执行；生产二进制
    的模拟器标志恒为 `false`，即使同时打开两个环境开关，也会在访问上游前返回
    `500 config_error`，不打开可能锁单的 `view=Modify`，不提交整单保存。
  - `GET /v1/contracts/{ord}/shipping-address` 代码使用 `ContractDetails.ashx?ord=...`，但
    真实页面仍返回 `uistate=modify` 且 `control.lockwatch=true`，加锁语义、释放方式与已填
    地址快照结构均未证实；真实进程同样恒返回 `500 config_error`，只允许离线模拟器。
  - `GET /v1/customers/{id}/shipping-addresses` 同样只可能在测试专用离线模拟器里执行；真实
    进程即使设置 `ZB_SHIPPING_ADDRESSES_ENABLED=1` 也在访问上游前返回 `500 config_error`。
    原因是列表页/回调没有客户列，网关无法从响应独立复核每条地址的客户归属；`company` 请求
    参数是否严格按客户服务端过滤尚未验证，不能仅凭该参数向调用方返回无法确认归属的地址。
    列表解析另有单客户实证，见上方更新。

### 1.1 隔离回环入口（只连本机假上游，不是生产能力）

- 默认生产构建**不包含**开启模拟器的入口，即使加两个 `ZB_SHIPPING_ADDRESSES_ENABLED=1` /
  `ZB_SHIPPING_ADDRESS_WRITE_ENABLED=1` 环境变量，`healthz.features.shipping_addresses.simulator`
  仍为 `false`，三条路径仍在访问上游前返回 `500 config_error`。
- 仅隔离回环联调二进制用 `cargo build --features shipping-simulator --locked` 构建，启动时显式传
  `--shipping-simulator`；`main` 会硬校验 `ZB_BASE_URL` 必须是 `127.0.0.1` 或 `[::1]`，监听地址也必须为回环 IP，模拟客户端关闭代理和自动跳转，
  否则拒绝启动，避免误连真实智邦。无该特性的二进制传此参数也会直接报错退出。
- 可执行入口：
  ```bash
  cargo build --features shipping-simulator --locked
  python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge
  python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge --serve
  ```
  自测模式覆盖健康能力、多客户列表、OpenAPI 创建后唯一条目回查/详情校验得到可信 `ord`、
  留空跳过、成功/幂等、来源变化/客户不符/审批/人工备注冲突、提交后拒绝/重复/不确定/回读不符、
  登录页不重发、超时回读确认/未确认、同合同并发拒绝、未知字段兼容与出站计数；`--serve` 打印
  一行 JSON manifest（bridge/mock/token/features/契约版本）后常驻供本机联调。
- 回环假上游使用合成页面夹具与全列 `cansave=true`，只验证契约与失败语义，**不证明**真实页面
  结构、真实可保存列、真实锁/审批或真实写入安全；`healthz.simulator=true` 只能出现在此模式。

## 2. 真实只读证据（2026-12-16 抽查，脱敏记录）

| 项目 | 证据 | 可信度边界 |
| --- | --- | --- |
| 客户地址真实来源 | 合同添加页 `contract.ashx?view=Add` 的 `addresslist` 内 `receiver` 列是 linkbox，其 autocomplete `url` 为 `../../../../SYSN/view/store/sent/sendaddresslist.ashx?company=@[company]`，`returndatacols` 映射 `addressId=id, receiver=receiver, mobile=mobile, phone=phone, AllAddress=AllAddress, zip=zip, DeliveryRemark=DeliveryRemark` | 证明销售开单合同页的客户地址选址来自该列表，不是「收货信息管理」 |
| `GET /SYSN/view/store/sent/sendaddresslist.ashx?company={id}` 列表壳 | 200；页面标题「收货地址」；存在 `PageInitParams`；`listview`：`MainList`、`keyfield=id`、`loadstate=noload`、`rows=0`、`page{recordcount:0,pagesize:10,pageindex:1,pagecount:0}`；表头可见列 `receiver/手机/固定电话/收货地址/邮编/DeliveryRemark` 与隐藏 `id`；**无关联客户/供应商列**；检索键 `person`、`serchkey`、`serchkeyTxt`、`personadress`；按钮「添加收货地址」→ `SendAddress.ashx?fromtype=list&company={id}&dataType=0` | 列表壳证据；**`?jax=zb` 回调 JSON 尚未经现有网关执行验证** |
| 地址添加页 `SendAddress.ashx?fromtype=list&company={id}&dataType=0` | 标题「收货地址添加」，`uistate=add`；字段含 `fromtype/person/company/wxUserId/fromWX/ShowOnPC`、`receiver`（含 changer 的 selectbox）、`phone`、`mobile`、`AreaIds`、`AreaSelect_0..3`、`Address2`、`Address`、`zip`、`istelDefault`（复选框「设为默认」）、`DeliveryRemark` | 默认标记在添加页存在；列表回调是否返回默认标记未验 |
| 客户地址列表权限/操作 | 列表 `listview.ui`：`checkbox=true`、`canfilter=true`、`editmodel=false`、`caninsert=false`；内联 `SysConfig AppVersion 32.27` | 未见列表内默认标记列或专用“设为默认”操作 |
| 合同添加/详情页 `addresslist` | 真实列（顺序）`addressId`、`receiver`（linkbox）、`mobile`、`phone`、`AllAddress`、`zip`、`DeliveryRemark`、`Areaid`；**仅 `addressId`、`receiver`、`Areaid` 的 `cansave=true`**，其余收件快照列为 editable 但无 `cansave` | 现有按快照列重建整单表单的写入方式在真实页会被拒；不能声称真实可写 |
| 空白合同地址行形态 | `addressId=0`（数字）、`receiver="__json:{\"fieldvalue\":\"\",\"links\":[]}"`、`AllAddress=" "`（空格）、`Areaid="0"`，其余空 | 非空行的 `__json`/`addressId`/`Areaid` 形态仍未验；空白行现按 `Empty` 处理 |
| 合同只读详情页 | 合同列表页 `detailsurl` 指向 `/SYSN/view/sales/contract/ContractDetails.ashx?ord={ord}`；页面标题「合同详情」；存在字段 `Company`（标题「关联主客户」）、`Company1`、`SpStatus`（标题「审批状态」）、`Complete1Name`（合同状态）、`mZt1`（出库状态）、`mZt2`（发货状态）、`PlanPreStatus` 等；`addresslist` 表同上；页面返回 `uistate=modify`、`control.lockwatch=true`，含 18 个操作按钮（「修改」→ `contract.ashx?view=Modify&ord=...`、删除、审核、预收款、换货、退货等） | `lockwatch=true` 是否导致 GET 加锁、如何释放未验；发现后已停止重复打开，不在真实流程使用 |
| OpenAPI `POST /webapi/v3/sales/contract/detail` | 传 `{"ord":...}` 返回 200 JSON，顶层 `Data/Code/Msg`；`Data` 含 `Htid`、`SpStatus`、`Complete1Name`、`mZt1`、`mZt2`、`PlanPreStatus`、`contractlist`、`addresslist`、`paybacklist`、`paybackInvoicelist`、`execListview`、`sendlist`、`kuoutlist`、`Changelist` 等；两份被授权抽查的历史合同 `Data.addresslist` 均为 `[]`；**响应没有客户 ID 字段** | 可作为非锁只读合同信息/字段核对来源，但不能证明非空地址行结构，也不能单独证明合同归属客户 |
| 移动端 `POST /sysa/mobilephone/salesmanage/contract/billlist.asp` | `htbh` 和 `title` 均模糊匹配。完整编号在当次样本唯一命中，返回字符串 `ord`、`htid`、`khmc`、金额/状态/日期等列。不存在的编号返回 0 行。列里没有收货地址，散列化 `khmc` 不能证明客户归属 | 仅供只读定位和交叉核对 |
| 等价只读 OpenAPI / 移动端客户选址查询 | 仓库已有文档（[API.md](API.md)、[REVERSE-ENGINEERING.md](REVERSE-ENGINEERING.md)）与 `zhibang-erp` 功能手册中，未找到已文档化的只读 OpenAPI 或移动端客户收货地址列表接口；OpenAPI 230 个接口仅知没有价格方案端点，不能据此断言一定没有地址端点，但**没有证据就不猜测路由** | 需要通过官方接口文档/管理界面进一步确认；当前不调用任何猜测路径 |

「收货信息管理」页 `/SYSN/uview/stock/Pages/Logistics/ReceiveGoodsList.ashx` 已确认是物流设置下
的另一套页面（标题「收货信息管理」，列为收货人/手机/电话/地址/关联客户/关联供应商/备注），
**不是**合同添加页 `addresslist` 的客户选址来源，代码已不使用该页。

**跨客户隔离风险**：列表页已观测的表头没有关联客户/供应商列；因此“返回的每行属于哪个客户”
无法由响应本身复核，只能信任请求里的 `company={customer_id}` 被上游严格过滤。在该过滤行为
通过多客户样本验证前，代码把真实进程的列表读取也列为未证实能力硬禁用（`GET` 直接
`500 config_error`，不访问上游、不返回地址），而不是只靠默认关闭或解析报错兜底。

## 3. 未验证项（不得当成已证实）

1. 单页之外的回调形态、ViewState 必需性、跨页列序与总数、空列表和末页仍待确认。
2. 已见 `IsTelDefault`，尚缺已知默认地址对照，`is_default` 对外保持 `null`。
3. 客户归属过滤：列表响应没有客户/供应商列；`company` 参数是否严格服务端过滤、跨客户是否
   绝对隔离，尚未用两个客户样本交叉验证。不能凭客户名或本地哈希声称归属已证实；写入前仍
   核对合同页 `Company` 与请求 `customer_id`。**在过滤隔离性验证完成前，真实进程的列表读取
   硬禁用（即使打开环境开关也不返回地址），仅离线模拟器可用。**
4. 非空快照在该单 Web 模型及 OpenAPI 详情已观察到，原始 HTML 的 `__json` 包装、`fieldvalue` 持久化值和跨单通用性仍未证实。
5. 合同锁与客户主键来源：`ContractDetails.ashx` 仍返回 `uistate=modify` 且
   `control.lockwatch=true`；GET 是否加锁、锁超时/释放方式未知。OpenAPI 合同详情无客户 ID；
   移动合同列表只有散列化 `khmc`，不能当客户主键；`ContractDetails` 的 `Company` 字段因
   可能加锁也不能算已证实的无锁客户主键来源。因此合同 GET/PUT 在真实进程继续禁用。
6. 专用设址入口与真实可写性：现有整单路径会重建 `addresslist` 快照列，但真实页只有
   `addressId/receiver/Areaid` 带 `cansave=true`；不存在已验证的专用、可编辑、不触发实际履约
   的设址入口。上述整单修改已触发审批，后续通知和履约影响仍未验。
7. 自动化审核/重审行为、保存后是否需要释放锁、保存响应分类（成功/拒绝/重复/不确定）在真实
   页面的实际文案与状态码未验。
8. 管理员在正常界面使用客户地址列表时的真实分页来源（每次翻页是否重发 POST、pagesize 是否
   可调）与默认地址 UI 展示规则。

## 4. 管理员按正常界面选定客户后可采集的最小脱敏结构清单

目的：在**不新增登录、不借用会话、不转发网页 POST、不输出真实个人信息**的前提下，由管理员在
正常界面只读选定客户，仅回传列表回调的**结构与类型**，用于补齐第 3 节缺口。管理员只观察一次
正常加载，不执行保存、修改、删除、设为默认、审核或任何写操作。

### 4.1 采集边界

允许采集并回传：

- HTTP 方法、路径、查询参数**名称与类型**（例如 `company` 为整数占位 `<customer_id>`、
  `jax` 为字符串 `"zb"`），响应状态码与 `Content-Type`；
- JSON 顶层键名与类型；`headers[]` 的 `dbname`、`title` 与其它属性名/类型；
- `page` 对象的字段名/类型与整数计数（计数不是个人信息，可给数值或写 `N`）；
- 每列的 JSON 类型：`string` / `number` / `boolean` / `null` / `object` / `array`；
  字符串是否以 `__json:` 开头及内部对象的键名/类型；是否为空值、是否为 `"0"` 哨兵；
- 是否存在默认标记列/字段、是否存在客户/供应商列（字段名/类型；不存在就写不存在）；
- 列表页按钮名称、是否有默认标记展示（只写结论，不截图含数据的页面）。

禁止采集或回传：

- 整页 HTML、HAR、原始响应全文、浏览器 Cookie/`Set-Cookie`、`session`/Token；
- `__ViewState`/ViewState 值（只允许写“存在且以 `GZ$` 开头”）、任何防伪/签名值；
- 真实行值：客户名、收货人、手机号、固定电话、详细地址、邮编、备注、真实行主键 `id`、
  真实客户 ID 或合同编号；
- 任何修改/保存/删除/设为默认/审核操作后的结果。

### 4.2 最小结构清单（逐项核对并回传）

**A. 请求侧**

1. 触发动作：正常界面「合同添加」→ 选择客户 → 点击/展开收货人地址选择后的那一次列表加载
   （只读选择，不点保存）。
2. 列表壳：`method` + `path` + query 参数名/类型（`company=<customer_id 整数>`）；
   页面标题/控件 id（如 `MainList`）与是否存在 `jax=zb` 回调。
3. 列表回调（若有 POST）：
   - 方法与 URL（query 参数名/类型，值用占位符/固定非敏感标志）；
   - `Content-Type`；
   - 表单字段名列表及每个字段的类型；隐藏字段只报“存在/前缀”，不报值；
   - `__ListViewPageInfo`（或等价分页字段）的 JSON 键名与类型；
   - 是否回填 `__ViewState`（只写：存在且以 `GZ$` 开头 / 存在但前缀不同 / 不存在）；
   - `__ListViewID` 的控件 ID、`__ajaxsign`、`__sys_msgid` 等字段名与值类型（如果值只是
     固定常量/控件名可写常量本身，不写会话相关值）。

**B. 响应侧（只给结构与类型，不给行值）**

4. 顶层：HTTP 状态码、`Content-Type`、顶层键名及 JSON 类型（数组注明元素类型）。
5. `headers`：按顺序给出每个表头的 `dbname`（必填，字符串）、`title`（字符串）、
   其它属性名/类型（如 `display`、`cansave`、`width`）；并注明是否有重复 `dbname` 或
   额外列（特别是默认标记、客户、供应商、操作列）。
6. `rows`：
   - 行是否是数组、单元格数是否等于表头数；
   - 对每一列分别给出：JSON 类型；是否可为 `null`；字符串是否为空串/空白；是否 `__json:`
     包装；`__json:` 内部对象键名与类型（如 `fieldvalue:string`、`links:array<object>`，
     以及 `links[].*` 的键名/类型；**只给空/非空标记与键名，不给文本**）；
   - 主键列 `id`：真实 JSON 类型（`string` 还是 `number`）、是否空、是否非零正整数形态
     （只写是/否，**真实值打码为 `<id>`**）；多次加载同一客户时同一行 `id` 是否稳定
     （只写“稳定/不稳定”，不报值）；
   - 默认标记：任一表头或行字段是否表示“默认地址”（写 `dbname/title/类型`；没有就写
     `absent`）；若有，UI 如何标识（字段值类型/图标文字，不写具体地址）。
   - 客户/供应商列：是否存在；有则给 `(dbname,title)` 与类型，不给值。
7. `page`（或等价分页对象）：`recordcount`、`pagesize`、`pageindex`、`pagecount` 的
   字段名与类型；单页/多页时的关系（如 `recordcount` 是否等于返回行数、`pagesize`
   是否为请求值、`pageindex` 是否从 1 起）；只给数字/布尔关系，不给地址内容。
8. 空值/特殊形态：记录空单元格的 JSON 表示（`null`/`""`/空白/`__json` 空对象）、
   空行哨兵，以及非空行是否与上述类型模式一致即可，不必给第二条真实行。

**C. 界面行为（只写结论）**

9. 该客户是否正常显示多条地址、是否显示默认标记列、是否有编辑/删除/设为默认入口
   （只写入口名称/存在性，不点击）。
10. 添加页 `istelDefault` 复选框保存后，列表界面是否展示默认标记（只写观察结论）。

### 4.3 可直接回传的最小脱敏结构模板（占位符可改）

```json
{
  "request": {
    "method": "GET|POST",
    "path": "/SYSN/view/store/sent/sendaddresslist.ashx",
    "query": {"company": "integer <customer_id>", "jax": "string? \"zb\""},
    "content_type": "application/json?",
    "form_fields": [
      "__Command:string(empty)",
      "__ViewState:string(present,prefix=GZ$)",
      "__ListViewID:string(MainList)",
      "__HeadersConfig:array",
      "__ListViewPageInfo:object{selpos:number,isdbsize:bool,recordcount:number,pagesize:number,pageindex:number,pagecount:number,IsApplyFormuled:number,NullDataNeedFormuled:number,endpos:number}",
      "__ListViewSubtotal:string",
      "__ListViewUiInfo:object",
      "__ajaxsign:number",
      "__sys_msgid:string"
    ]
  },
  "response": {
    "status": 200,
    "content_type": "application/json",
    "top_keys": {"headers": "array<object>", "rows": "array<array>", "page": "object"}
  },
  "headers": [
    {"dbname": "id", "title": "id", "extra_props": {"display": "string"}},
    {"dbname": "receiver", "title": "收货人"},
    {"dbname": "mobile", "title": "手机"},
    {"dbname": "phone", "title": "固定电话"},
    {"dbname": "AllAddress", "title": "收货地址"},
    {"dbname": "zip", "title": "邮编"},
    {"dbname": "DeliveryRemark", "title": "备注"}
  ],
  "row_schema": {
    "cell_count_equals_headers": true,
    "id": {"json_type": "number|string", "empty": false, "zero": false, "stable_across_loads": true},
    "receiver": {"json_type": "string|object", "wrapper": "plain|__json", "__json_keys": {"fieldvalue": "string", "links": "array<object>"}},
    "mobile": {"json_type": "null|string", "wrapper": "plain|__json"},
    "phone": {"json_type": "null|string", "wrapper": "plain|__json"},
    "AllAddress": {"json_type": "null|string", "wrapper": "plain|__json"},
    "zip": {"json_type": "null|string", "wrapper": "plain|__json"},
    "DeliveryRemark": {"json_type": "null|string", "wrapper": "plain|__json"},
    "extra_columns": [],
    "default_marker": {"present": false, "dbname": null, "title": null, "value_type": null},
    "customer_or_supplier_columns": []
  },
  "page_schema": {
    "recordcount": "number",
    "pagesize": "number",
    "pageindex": "number",
    "pagecount": "number",
    "single_page_rows_equals_recordcount": true
  },
  "ui_notes": "只写按钮/字段/是否展示默认标记，不含真实行值"
}
```

说明：若真实回调不是这个结构，按实际字段名/类型照实填写（保留未知字段名与类型），不要为了
匹配模板而改字段名；`row_schema` 只需描述一行的类型模式，不要贴任何真实行值。上表中的固定
常量（如 `MainList`、`jax=zb`）来自已观测页面/合同页线索，回调是否一致仍需以管理员实测为准。

## 5. 后续最小验证顺序（未执行；只读且需协调者/运维确认）

前置：任何真实上游调用必须遵守单并发、使用现有授权通道、不得挤掉生产会话、不得另起登录、
不得输出凭据或真实个人信息、临时原始页面解析后立即删除；禁止对生产历史合同打开 Modify、保存、
审核或触发履约/通知。

1. **管理员回传最小结构**：按第 4 节只采集结构与类型；比对当前解析器期望的 7 列
   （`id/receiver/mobile/phone/AllAddress/zip/DeliveryRemark`）与 `headers/rows/page`；
   不一致时只按实测结构改代码与合成夹具，保持失败显式报错。**注意：结构核对通过也不自动
   解除真实进程列表禁用**，还必须完成第 4 步的客户过滤隔离验证。
2. **受控只读回调执行**：若运维提供可串行执行 `sendaddresslist.ashx?company={id}&jax=zb` 的
   受控只读方式（不另登录、不写、不锁），先以 `pagesize` 较小、`pageindex=1` 串行试一次，
   核对响应是否为 JSON、`headers/rows/page`、行主键类型、`__json`/空值形态与分页；
   确认登录计数/重登计数不变，不保留原文，只把脱敏结构写入文档与合成测试夹具。
3. **空/分页/默认标记**：核对 `recordcount=0` 空列表形态、多页表头一致与行主键去重；
   若回调存在默认标记字段，再决定 `is_default` 是否从 `null` 升级并补测试；否则继续 `null`。
4. **客户过滤与归属**：在管理员正常界面或隔离只读样本上确认 `company` 参数的服务端过滤，
   并用两个客户样本交叉确认不会返回对方的行（只记录脱敏集合/计数结论，不输出行值）；
   不以客户名或哈希做归属证明。若无法确认隔离性，真实进程列表读取继续硬禁用，文档和接口
   继续注明归属依赖合同页 `Company` 与请求 `customer_id` 的比对，不扩大写入。
5. **非空合同快照**：由协调者提供已生效、允许只读的合同样本，优先走无锁的 OpenAPI
   `sales/contract/detail` 或经确认不会加锁的只读通道；确认非空 `addresslist` 的单元格形态、
   `addressId` 与客户地址的关联以及空白哨兵。禁止为了取样本打开生产合同 Modify。
6. **锁/审批/履约与写入口**：确认 `ContractDetails.ashx` 的 `lockwatch` 是否加锁及锁释放方式、
   是否存在专用且不触发履约/通知的设址入口、实际 `cansave` 列与保存响应；只有以上证据齐全且
   协调者给出专用非履约测试合同，才评估最小真实 E2E（写前读、回读、逐字段/明细对比、
   锁释放检查、超时对账、禁止盲重发）。在此之前真实 PUT 保持硬禁用。
7. **回传记录**：把脱敏页面固件、字段映射与未验结论更新到仓库；不要把生产页面含客户名、
   电话、地址贴进仓库或日志。

## 6. 已覆盖的离线语义（合成夹具）

- 真实进程硬门禁：列表 GET、合同 GET/PUT 在生产二进制里都不开放；即使设置
  `ZB_SHIPPING_ADDRESSES_ENABLED=1` / `ZB_SHIPPING_ADDRESS_WRITE_ENABLED=1`，也都在访问上游前
  返回 `500 config_error`，`healthz.features.shipping_addresses.{contract_version,simulator,read_enabled,write_enabled}`
  为 `shipping-addresses/v1 / false / false / false`；只有隔离回环二进制（见 §1.1）可执行这些路径。
  旧版（不含本能力）网关没有 `features` 字段，三条路径是 `404` 空响应体，不是 `500 config_error`；
  调用方能力探测必须以 `healthz.features.shipping_addresses` 为主并兼容这三种形态。
- 客户列表协议（仅离线模拟器）：先 GET `sendaddresslist.ashx?company={id}` 取列表状态，再 POST 同路径
  `?company={id}&jax=zb` 取 JSON；表头按 `dbname` 精确查找
  `id/receiver/mobile/phone/AllAddress/zip/DeliveryRemark`，缺列/重复列/未知结构报错；
  逐页校验列数与完整表头顺序一致、行主键非空且非 `"0"`、主键不重复、解析行数等于
  `recordcount`、`pagesize` 在 1..=500；结构完整的 `recordcount=0` 才返回空列表；空
  `__json` linkbox 归一为 `null`，损坏的 `__json` 报错。`is_default` 恒 `null`。
  正例多页已覆盖：两个客户各自两页分别拼接并核对 `company=7` / `company=8` 请求与结果互不串；
  列表响应不提供客户/供应商列，也不做本地客户筛选（归属依赖上游 `company` 查询，仍待真实多客户实证）。
- 合同地址解析：真实 8 列 `addressId/receiver/mobile/phone/AllAddress/zip/DeliveryRemark/Areaid`；
  空白行哨兵 `addressId=0`、`Areaid="0"`、空 linkbox `__json` 视为 `Empty`；备注、部分字段、
  未知非空列、多行内容分别按 `Occupied`/`UnknownContent`/`Ambiguous` 处理，不冒充空地址。
  严格按 `Company` 唯一取值，禁止标题兜底。客户主键包装只取 `fieldvalue`。合同收件人支持对象及合成 `__json` 内唯一无冲突的 `links[0].title`，多链接或额外歧义值拒绝。审批 `SpStatus` 空值不选首项。地址行长度必须与表头一致，对象型 `fieldvalue` 拒绝解析。列表回显页码、总数或页数漂移均返回 502。
  `Company` 缺失、重复（含同值）、非正整数或合同不存在
  分别显式 `502 upstream_error` / `404 not_found`，零提交；与请求 `customer_id` 不符为
  `409 customer_mismatch`（零提交）。
- 地址标识：`address_id` 为不透明稳定哈希（绑定客户 + 上游行主键）；`address_version` 绑定
  客户、地址 ID、全部收件字段与默认标记，同 ID 修改任一字段都会变化。
- 写入前置（仅离线模拟器）：来源地址写前重读与最终提交前复查；同 ID 改值或请求旧/错版本 ->
  `409 address_changed`；`address_id` 不在当前客户列表（含其他客户 ID 或不存在）->
  `404 not_found`；来源地址全空 -> `422 invalid`（不打开合同页）；合同 `Company` 与请求
  `customer_id` 不符 -> `409 customer_mismatch`；目标已有不同/部分/仅备注人工信息 ->
  `409 address_conflict`；读后人工修改（两次 GET 之间）-> `409 address_conflict`；
  非 `modify`、多行空白行、快照列 `cansave=false`、已审批或审批未知/缺失/多值 ->
  `409 state_conflict`（第二次复读审批变化同样拒绝）；以上全部零提交。真实页形态夹具（仅
  `addressId/receiver/Areaid` 可保存）会在写前被 `state_conflict` 拒绝。
- 幂等：目标仅一行、与来源快照完全一致且无非零引用、备注或未知非空列 -> `200`，零提交；即使合同已审批也只做
  只读确认（零提交、不触碰审批）。连续相同 PUT 第二次命中幂等。
- 提交后语义：隔离模拟器回读确认目标快照，且除唯一地址表行和根保存时间戳外页面 JSON 完全一致 -> `200`（包含提交超时但上游实际已生效、
  上游提示重复但回读已生效的情况）；保存成功但回读不符 -> `502 readback_mismatch`；
  上游明确拒绝 -> `409 upstream_rejected`；重复提交提示且回读未确认 -> `409 upstream_duplicate`；
  临时错误/无法识别响应/非超时连接异常（含返回登录页）-> `502 upstream_uncertain`；
  超时且未确认 -> `504 upstream_timeout`。提交后的错误都提示先 GET 对账、不要自动重发，
  不称为「零提交」；五项回读逐字段失配均有测试。正式路径（含 `/manual`）提交后仅在
  HTTP 200 后立即独立回读：目标地址引用/地区/五项/备注、`customer_id` 与跨页稳定合同投影
  （`contract_version` 相等）一致才返回 `200`，不要求正文恰为 `保存成功`，也不再用整树深比较
  （Modify → ContractDetails 布局差异不会误判 `readback_mismatch`）；回读不满足保留待核记录
  并按不确定结果返回；网络超时/非 200 不重发、不内联回读，保留待核记录等待只读 GET 对账。
- 写请求不重发：收货地址保存路径使用单次提交，即使响应是登录页/302/401/403 也只令会话失效并
  回读对账，不会自动重登后再次 POST；只有既有合同明细补写路径保留原重试语义。
- 地址表在整个页面树中必须唯一，GET、PUT 两次预读、幂等判断、提交后回读共用同一检查。重复表即使第一张完全匹配也不能成功。旧合同明细兼容路径不变。
- 未确认提交跨请求保护：保存前冻结待核摘要。模拟器域为整单基线 + 提交版本时间戳；正式域
  （`formal-shipping-pending-v1`）绑定本次目标地址（合同、客户、来源行主键、地区、五项快照、
  备注），域分离且不含 PII 明文，仅落 32 字节摘要。请求取消或未确认后按合同阻止所有后续 PUT，
  零额外出站。只有待对账状态下开始的 GET 能核销：模拟器要求整单基线与提交版本匹配；正式要求
  锁下用当前唯一已占用、无未知内容的地址行重算出同一摘要，当前地址不匹配则保持阻断。旧 GET
  不能解除更新的记录。保存前持久化随机代号和摘要，核销需重新取得锁并匹配原代号和摘要。记录跨
  同目录重启保留，无自动到期，不能靠重启判断是否可重发。详见 [API 对账约定](API.md)。
- 并发保护范围：同机共享持久目录按上游 origin 和 `ord` 持有独占文件锁，覆盖「来源预检 → 合同读/复读 →
  提交 → 回读」整个窗口；窗口内（测试分别在列表读取、合同复读、保存 POST、回读 GET 四个阶段
  阻塞首个请求）第二个同 `ord` 请求直接 `409 state_conflict`，零额外上游请求、零额外保存。
  **范围限制**：只保护同机共享同一可靠本地文件系统目录的协作进程，不覆盖独立卷、上游别名或跨机，也不能替代上游锁/条件更新；真实
  上游仍因未验证可靠锁/条件更新证据而硬禁用。
- 出站请求账本（合成假上游，单 Web 会话；`P` 为来源列表页数）：
  - 客户列表 GET：列表壳 1 + 回调 P；
  - PUT 首次来源预检/版本冲突：列表壳 1 + 回调 P（0 合同 GET、0 保存）；
  - PUT 首次合同读拒绝/幂等：列表壳 1 + 回调 P + 合同 Modify GET 1；
  - PUT 第二次复读拒绝：列表壳 1 + 回调 P + 合同 Modify GET 2；
  - PUT 提交前最终来源复查失败：列表壳 2 + 回调 2P + 合同 Modify GET 2；
  - PUT 成功/提交后未确认：列表壳 2 + 回调 2P + 合同 Modify GET 2 + 合同详情回读 GET 1 +
    保存 POST 1（P=1 时为 8 次业务请求；同一模拟会话再加热启动登录 2 次，共 10 次）；
  - 提交响应登录页触发重登只增加认证 2 次并回读，保存 POST 仍只有 1 次（同会话共 12 次）。
  每个冷 Web 会话首次认证固定为 login + checkin 2 次 POST；生产装配来源列表与合同写入使用
  两个独立会话，冷启动认证次数会高于单会话测试夹具。
- 设址专用表单重建见 `src/shipping/preserve.rs`。两次读到的整单都必须能按原字段名、列序和行序重建，且生成表单一致。仅替换 `addresslist` 五项。地址表序列化对齐浏览器：2026-12-18 真实 Modify 页只读实测 `Bill.getBillData` 产出的 `addresslist` 按 cansave 列（`addressId/receiver/Areaid`）三列整表编码，空白行实测 35 字符恰等于该形态；选址后页面网格模型虽是完整 8 列（`lvw_JsonData_addresslist`，其中 receiver 提交空串、显示名由服务端按 addressId 派生，实测保存重开后第一行为数字 addressId、空串 receiver、真实数字 Areaid），但不进入提交序列化，网关不按 8 列展开。真实保存请求的 `__uilayout` 无可稳定复现的取值，服务端可省略（生产明细写入已证明），网关不发送。保留字符串空白和前导零，整数和布尔值按表单文本传输。`__json` 只接受明确字符串 `fieldvalue` 和可省略的空 `links`，不取候选值。对象、显式 null、控制分隔符、声明与网格不一一对应、不可保存列、行宽不符均在保存前拒绝（叶控件缺 `value` 的接受边界见下方浏览器规则）。带 `children` 的分组：`dbname` 是布局元数据（如 `companydiv`），提交的是子字段，不提交分组名；分组自身带 `value` 时按独立字段与子字段一并保留，父值无法无损还原、父值分组缺 dbname、子字段与表头重名仍在保存前拒绝。叶控件取值对齐浏览器 `Bill.getBillData`（生产 Modify DOM 只读实测）：`textbox`/`hiddenbox`/`intbox`/`editorbox` 缺 `value` 提交空串（`defvalue` 不代替 `value`）；`textlabel` 提交渲染后的 `label.innerHTML`（初始化来源是非空 `defvalue`，仅非空有实测依据；实测 `slectBzHl` 页面 `value` 与实际提交值不同、不参与提交；缺/null/空串 `defvalue` 无法确定渲染值，按 `reason=defvalue-absent/defvalue-null/defvalue-empty` 拒绝）；`nullspace`/`button` 布局占位与页面按钮不提交。显式 null、未知/缺失 uitype 仍拒绝；错误消息只含 dbname/uitype/reason，不含字段值。明细补写保留既有兼容规则。
- 合成回归核对实际 POST 的所有字段，覆盖多行明细、4102、附表和返利。收到直接主键后分别查编号和主题，遍历全部候选页，各自精确唯一且同单才继续。`pagecount` 若出现必须等于按总数和页大小计算的页数。回环用子串模拟模糊匹配，保留旧驱动的整数 `Id/ord` 和客户名兼容列。现场主题返回列、排序及跨页一致性尚未验证，正式设址仍关闭。
- 分页没有一致快照，等量增删可能无法检测。仅编号部分命中的无关行允许空主题，精确候选和详情须逐字匹配原主题。详情页及修改页根 `ord` 须为唯一正整数且与路径相同，空址也必须核对。
- 创建绑定与留空：调用方必须先取得可信创建回执，再用完整列表唯一编号回查和详情核对 `ord` 并冻结 `customer_id`；
  未选地址时完全跳过 PUT，合同保持空白（GET 返回 `null`），不填默认、不清空、不回退档案地址。
  回环自测覆盖该链路，并校验创建后回查 ord、详情编号/客户一致。
- 日志/错误脱敏：不记录地址内容、请求表单或上游原始响应体；上游文案中的 6 位以上连续数字
  打码并截断，错误响应不泄漏原始手机号/私有响应体。

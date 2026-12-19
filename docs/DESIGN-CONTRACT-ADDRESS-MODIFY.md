# 合同收货地址修改 API 重设计（Modify 表单路线）

状态：已实施；本地验证与测试实例 E2E 完成，当前提交 PR CI、发布与部署待完成
分支基线：`feat/contract-address-modify-api` 从 PR #34 头 `a013475` 切出；main 当前为
`cced0ca`（已含 PR #33 与 #34，未自行合并任何 PR）。

## 0. 盘点与范围

- 旧实现：`PUT /v1/contracts/{ord}/shipping-address` 与
  `PUT /v1/contracts/{ord}/shipping-address/manual` 都在 `src/shipping.rs`，和
  `contracts/submissions.rs`、`route contract_detail_fields`、`shipping/completion.rs`、
  `shipping/journal.rs`、`tools/shipping-loopback/loopback.py` 共用
  `shipping::journal::Slot` 锁、`.pending` 待核记录、完成提交账本和模拟器协议。
- 结论：**不删除旧 API，不拆共享 `Slot`/待核/完成账本/detail-fields 链路**。新增独立模块
  `src/shipping/address_modify.rs` 和新路由，作为可审阅的替换实现；旧路由语义保持不变。
  两套入口仍共用同一合同文件锁和 `.pending`，所以彼此与 `detail-fields` 仍互斥。
- 已读既有依据：`docs/API.md`、`docs/SHIPPING-ADDRESSES.md`、`docs/SHIPPING.md`、
  `docs/ARCHITECTURE.md`、`docs/REVERSE-ENGINEERING.md`、PR #33/#34 内容与审阅记录。
  PR #34 的审阅阻断点是“忽略叶 `TimeStamp` 没有形状/身份约束”；本设计把它升级为可收集、
  可核对、只对已证实身份放行的显式令牌白名单，不再按字段名模糊过滤。

## 1. 路线比较

| 路线 | 证据 | 结论 |
| --- | --- | --- |
| 完整 Modify 表单序列化 | ego-browser 在测试实例 `192.168.2.49`、专用非履约合同 `BRIDGE-TEST-20261218184628`（ord=132）实际点击“修改”、选址、保存并回读详情；页面 URL `/SYSN/view/sales/contract/contract.ashx?view=Modify&ord=PW2_MjMx` | **采用**。这是唯一有真实保存证据的整单路线，保留整页字段原值，仅替换地址表指定值 |
| 专用窄接口 | 尚无任何浏览器证据证明存在，不能假定可只 POST 地址字段 | 不采用；不得猜测或尝试未实证的上游接口 |

## 2. 真实测试实例 E2E 证据边界（仅一次，不重放）

事实来源：真实测试实例上的浏览器观察、隔离 Bridge API 和写后读取。仅对专用测试合同
`BRIDGE-TEST-20261218184628`（ord=132）发起了一次被确认的地址保存；拒绝请求均在发送前失败，
没有合同副作用。不要对该合同再做第二次真实写入。正式 Bridge `8099` 与其他合同未访问。

### 2.1 观测到的事实

- 合同详情操作链用 `app.pwurl(132)` 混淆 `ord`；详情 `ContractDetails.ashx?ord=PW2_MjMx&view=details`，
  修改页 `contract.ashx?view=Modify&ord=PW2_MjMx`。Modify hidden `Htord=132`、`company=4787`。
- 收货地址行 linkbox 打开 `sendaddresslist.ashx?company=4787`，结果列表是当前客户 2 条地址。
  选中第二条目标地址后，`addresslist` 重建为单行，页面模型含
  `addressId/receiver/mobile/phone/AllAddress/zip/DeliveryRemark/Areaid` 八列；目标行收件字段来自
  所选地址（真实值脱敏，不写入仓库）。页面/选择器都传 `company=4787`；**没有**用另一查询独立
  验证该数字与客户实体 ID 的映射，因此代码只做合同页 `Company` 与请求 `customer_id` 的严格相等，
  不把一次观测扩写成厂商数据模型保证。
- 真实 `PageInitParams.addresslist.rows` 的 `addressId` 只是页面/所选行可见键；协调者明确未在
  选中后另行独立提取目标 ID，故本设计不声称浏览器已独立证明目标 `addressId` 持久化值。网关自身
  以客户列表解析出的 `address_id`、合同提交表单及写后详情回执三者一致性为准。
- 保存前 Modify 页根 `savetimestamp=ZB…S0089`，叶 `TimeStamp` 页面模型 `uitype=textbox`，实际 DOM 是
  `<input type=text name=TimeStamp>`，浏览器 `Bill.getBillData` 将它作为 `TimeStamp` 字符串提交。**只有一份
  保存前 Modify 快照，未在保存后再打开 Modify 对比令牌**，不能声称保存后令牌如何变化；本设计仅
  依据“同一次 Modify 读取中根/叶令牌都是动态令牌、浏览器保存提交当次最新值”和两次只读诊断证据。
- 点击保存后直接回合同列表；重新加载合同详情确认收件人、手机、电话、地址变为目标地址；合同总额/
  优惠后总额仍 52，同一产品明细仍在，审批无需审批，合同状态生效执行中，未出库、未发货；详情仍有
  一期开票计划 52、未开票。`4023` 明细物流公司提交值与详情显示均为 1111。
- 发现一处**同页快照展示差异**：表头自定义物流公司字段 `!B__SysCusmf_0_11001_509_0` 的
  `PageInitParams.value` 为空、`defvalue` 为“上海鹏雨物流”，DOM select 初始显示空；合同明细
  `4023` 实际值为 1111。保存后未重新打开 Modify 核对表头自定义字段，故不能断言它保持或变化；
  也不能把该字段与 4023 混为一列。Change/Details 页面快照本身存在业务细节展示不完全一致。
- 未采集 Changelist 精确值；修改原因编辑器保存前为空，保存后未重新打开 Modify；因此**不报告**
  Changelist/修改原因保持。
- 保存触发合同“通知添加”：自动打开 `notice.ashx?datatype=11001&act=0&act=contractlist&fromid=PW2_MjMx…`，
  默认通知对象所有人员；操作者切换“以下人员”，只勾选标签为 `bridge` 的一个账号并保存测试正文。
  通知列表当时显示 0 条（未检索），但重新加载合同详情的“通知信息”出现这条新通知，正文、发布
  人员和自动化测试账号时间吻合。由此只确认 UI 选人仅选 bridge 且合同详情产生了该通知；**没有**
  用 bridge 身份登录收件箱验证实际收件范围。
- 合同状态为非履约测试合同，详情确认未出库/未发货。后续 API 实测由隔离 Bridge 在服务器
  `127.0.0.1:18099` 使用自动化测试账号完成：错误 `ord=132` 未掩码时 API 在保存前返回
  `409 state_conflict`；页面令牌类型被错误限制为 hiddenbox 时保存前返回 `502 upstream_error`。
  修复 URL 为浏览器一致的 `PW2_MjMx` 掩码并允许已实测 `textbox` 后，使用一次新 UUID 请求，
  API 返回 `200 confirmed`、账本 `confirmed/attempted=true`，独立 GET 回读 `customer_id=4787`，
  地址五项均与唯一目标地址匹配。服务器临时 Bridge 与构建源码随后清理，正式 `8099` 未变。

### 2.2 设计上的直接约束

1. 通知是 ERP 保存动作的独立副作用，网关不调用通知接口，也不能用地址回执证明通知收件范围。
   部署门禁必须要求运维预先把该测试合同/账号的通知对象限定为 bridge，并在写后人工核对通知记录。
2. 自定义表头字段和明细 `4023` 的展示/值不能按“页面 DOM 显示值”猜写；整单表单只按页面真实
   序列化值原样保留，任一未知值形态拒绝保存。写后核验只声明已证明范围（合同稳定投影、目标地址
   引用与快照、客户归属），不宣称验证了所有自定义字段展示或通知。
3. 动态令牌白名单只包含已实测的根 `savetimestamp` 与唯一叶 `TimeStamp`（页面模型 `textbox`；
   兼容已知的 `hiddenbox` 形态）；不把其他
   业务细节漂移一并忽略。

## 3. API 设计

### 3.1 Endpoint

- `POST /v1/contracts/{ord}/shipping-address-submissions`
  新增修改请求；同步执行一次保存与写后回读；`{ord}` 必须是规范十进制正整数。
- `GET /v1/contracts/{ord}/shipping-address-submissions/{request_id}`
  只读查询提交账本状态/审计，不访问上游、不核销、不重发。
- 旧 `GET/PUT /v1/contracts/{ord}/shipping-address` 与旧 `.../manual` 保留不变，供兼容与
  `GET` 对账。响应均带 `Cache-Control: no-store`。

### 3.2 请求 JSON（严格，不允许任意字段）

```json
{
  "request_id": "9f1c7d1e-6a4c-4c1e-9e0e-6d6b2a1f0c11",
  "customer_id": 4787,
  "expected_contract_version": "来自合同 GET 的 contract_version",
  "expected_address_revision": "来自合同 GET 的 address_revision",
  "replace_existing": false,
  "selection": {
    "address_id": "来自客户列表的 sa_…",
    "expected_address_version": "来自客户列表的 v1_…"
  }
}
```

- 所有键必填，未知键、重复 JSON 键、类型不符、非 `application/json` 均 `400 bad_request`。
- `request_id` 必须是规范小写 UUIDv4；`customer_id`、`ord` 为正整数；`address_id` 为 `sa_` +
  43 位 base64url；`expected_address_version` 为 `v1_` + 43 位 base64url；
  `expected_contract_version`、`expected_address_revision` 非空、无控制符/首尾空白且长度受限。
- 请求体**没有**任意整单字段、地址快照字段或备注字段。客户端只能选客户地址和期望版本；
  地址行八列的其余值只能由网关从冻结来源地址与页面模型派生。
- 客户/合同校验：来源列表按 `company={customer_id}` 重读且版本绑定客户、行主键、五项收件字段、
  地区与备注；合同页唯一 `Company` 字段必须等于请求 `customer_id`，否则
  `409 customer_mismatch`（缺失/多值/非数字 `Company` 为 `502 upstream_error`）。

### 3.3 响应 JSON 与状态码

成功（含幂等返回）`200`：

```json
{
  "ok": true,
  "schema": "contract-address-modify/v1",
  "ord": 48,
  "request_id": "…",
  "customer_id": 7,
  "contract_version": "…",
  "address_revision": "…",
  "shipping_address": {
    "recipient": "…",
    "mobile": "…",
    "phone": null,
    "address": "…",
    "postal_code": "…"
  },
  "state": "confirmed",
  "attempted": true,
  "replayed": false
}
```

查询 `200`：

```json
{
  "ok": true,
  "schema": "contract-address-modify/v1",
  "ord": 48,
  "request_id": "…",
  "state": "unknown",
  "attempted": true,
  "confirmed": false,
  "retry_allowed": false,
  "error_code": "upstream_timeout",
  "request_digest": "sha256 hex…",
  "target_digest": "sha256 hex…",
  "updated_at": "2026-12-19T00:00:00Z"
}
```

- `state`：`sending`（已落盘发送意图、结果未落盘）、`unknown`（已尝试或结果未知/未确认）、
  `confirmed`（回读确认，或零提交确认当前已一致）。
- `attempted`：`sending` 为 `null`（不能判断上游是否收到）；`unknown/confirmed` 为布尔。
- `confirmed`：仅 `confirmed` 为 `true`；`retry_allowed` 恒 `false`。
- 不存在记录 `404 not_found`，并提示“不能据此推断未发送”；账本损坏/不可用 `409
  state_conflict`。

错误码沿用统一信封：`400 bad_request`、`401 unauthorized`、`404 not_found`、`422 invalid`、
`409 address_changed/address_conflict/customer_mismatch/state_conflict/upstream_rejected/
upstream_duplicate`、`500 config_error`、`502 upstream_error/readback_mismatch/
upstream_uncertain`、`504 upstream_timeout`。写后错误 `hint` 指向只读 GET 对账与提交记录查询，
不提示自动重发。

### 3.4 幂等键与重试策略（明确不自动重试）

- `request_id` 作为显式幂等键，绑定 `(upstream origin, ord, request_id)`；账本保存完整请求
  结构化摘要 `request_digest` 与目标地址摘要 `target_digest`（不存 PII）。
- 相同 `request_id` + 相同摘要：永不再次 POST。`confirmed` 状态仅在当前只读回读仍命中同一目标
  摘要时返回 `200 replayed:true`；若合同后来又被其他写入改动，返回 `409 state_conflict`，
  禁止把旧请求重放成新写入。`sending/unknown` 有 `.pending` 时返回 `409 state_conflict`
  零出站；若 `.pending` 已被只读 GET 对账核销且当前目标命中，则收敛为 `confirmed` 并只读返回。
- 相同 `request_id` + 不同请求摘要：`409 state_conflict`，零出站。
- 新 `request_id` 但目标合同已有 `.pending`：`409 state_conflict`，零出站；必须先只读 GET
  对账解除。目标当前已完全一致（无备注、无未知列）时零提交幂等 `200`，并在账本记为
  `confirmed attempted=false`。
- 写请求只发送**一次**：超时、连接异常、非 200、回读不符都不自动重发、不自动重试保存 POST。
  结果未知时保留 `.pending`，由 `GET /v1/contracts/{ord}/shipping-address` 当前目标命中后重算正式
  待核摘要核销；之后相同请求才能只读返回成功。网关登录失效也不重发保存 POST。
- 账本阶段：`sending`（POST 前同步落盘）→ `unknown`（POST 后未确认/回读不符/错误）或
  `confirmed`（HTTP 200 + 回读目标/客户/稳定投影匹配）；零提交幂等直接 `confirmed
  attempted=false`。`sending` 跨进程崩溃保持不确定，不因重启当作未发送。

### 3.5 授权、安全与部署门禁

- HTTP 层沿用 Bearer：设置 `ZB_ACCESS_TOKEN` 时所有新路由需匹配 Bearer；`ZB_SHIPPING_LIST_TOKEN_FILE`
  的列表专用令牌**不能**解锁提交/查询路由。上游 Web 操作仍用独立的 `ZB_SAVE_USER/ZB_SAVE_PASSWORD`
  （合同修改权限）；调用方 OpenAPI 身份不用于此 Web 保存。
- 新开关 `ZB_SHIPPING_ADDRESS_MODIFY_ENABLED=1`，默认关闭。新端点可用要求：
  该开关 + `ZB_SHIPPING_ADDRESSES_ENABLED` + `ZB_SHIPPING_CONTRACT_ENABLED` +
  `ZB_SHIPPING_ADDRESS_WRITE_ENABLED` + 全局 `ZB_ACCESS_TOKEN` + 合同写入账号，且正式
  （非 `--shipping-simulator`）模式；`--shipping-simulator` 下新端点为关闭，避免模拟器协议
  误用正式语义。能力探测新增 `features.shipping_addresses.address_modify_enabled` 与
  `capabilities.shipping.modify_write`，默认 false。
- 状态目录必须为受信本地/可靠文件锁目录；账本/锁文件检查普通文件与校验摘要，拒绝符号链接、
  损坏或短写。请求、日志、账本均不得含真实凭据；日志不记录页面值、令牌值、PII，账本只存
  SHA-256 摘要和状态枚举；拒绝诊断只报字段名/原因分类。
- 生产门禁：唯一真实 E2E 只覆盖测试实例的 `BRIDGE-TEST-20261218184628`（ord=132、company=4787
  同值绑定、无需审批、未履约/未出库/未发货）一次保存。启用任何实例前运维须确认页面结构与已实证
  版本一致、使用专用非履约测试合同验证、确认通知对象已限定 bridge；网关写后不验证通知内容/
  收件范围，也不保证所有自定义字段展示。未验证边界不得宣传为全面生产覆盖。

## 4. Modify 表单与数据保真设计

### 4.1 地址行、addressId 与七字段联动

- 页面 `addresslist` 真实列名：`addressId/receiver/mobile/phone/AllAddress/zip/DeliveryRemark/
  Areaid`（八列）；新实现要求列集合完整且唯一，`addressId/receiver/Areaid` 为唯一可保存三列
  （`cansave=true`），其余五列不得可保存，任何额外可保存列/缺列/重复列/行宽异常 fail closed。
- 读模型：`receiver` linkbox 的显示名来自 `links[0].title`/显示值，隐藏 `fieldvalue` 才是表单
  提交值；选中地址后真实浏览器 `Bill.getBillData` 提交三列 `addressId=目标行键`、`receiver=""`、
  `Areaid=目标地区键`，表格其他五列在提交时由服务端按 `addressId` 派生。网关按同样三列序列化
  （字段分隔 `01 03`、行分隔 `02 04`、不发送 `__uilayout`），收件人显示名不进入提交。
- 请求只选来源 `address_id`/`expected_address_version`，网关先把列表行解析为完整的来源地址
  快照（`recipient/mobile/phone/AllAddress/zip/DeliveryRemark/areaId/raw_id`），版本绑定客户、
  行主键、五项收件字段、地区和备注；写前、两次 Modify 读之间及提交前都复查来源版本。地址八列
  与来源同一性在提交后由详情回读的 `addressId`、`Areaid`、五项快照、备注、客户归属共同验证。

### 4.2 快照、版本与并发

- 首读 `Modify` 前先解析来源地址，随后读第一张 Modify 页；必须 `uistate=modify`、唯一公司字段
  等于请求 `customer_id`、`contract_revision` 等于 `expected_contract_version`、
  `address_revision` 等于 `expected_address_revision`。
- 目标合同地址表只能是空（哨兵行）或唯一已占用且无未知内容/无额外列的行；已有不同/部分人工
  信息且 `replace_existing=false` -> `409 address_conflict`；`replace_existing=true` 才允许覆盖
  已占用行；未知/多行/`unknown_extra` / 不可保存列等 -> 显式拒绝。整单必须是允许保存的状态
  （`check_write_approval` 原规则），不传审批人、不自动反审/重审。
- 提交前再次读取 Modify 页，重新校验 `uistate`、客户、合同版本、地址修订、来源版本，并重建
  最终表单；两次表单除严格分类的动态令牌外任一键/值/形状差异都拒绝 (`409 state_conflict`)。
- 整个“来源预检→首读→复读→提交→回读”期间持有与 `detail-fields` 相同的合同文件锁和 `.pending`
  保护；第二个写入请求/明细字段写入零上游出站直接 `409 state_conflict`。写后只读 GET 仅在当前
  目标摘要命中时核销正式待核；锁/账本/状态目录故障 fail closed。

### 4.3 动态令牌证据收集与白名单（严格 fail closed）

每次 Modify 读取独立收集并校验：

1. 根 `savetimestamp`：必须是唯一根键、非空字符串、无首尾空白/控制符；作为该次页面的
   `__billsavetimestamp` 提交值。
2. 叶 `TimeStamp`：在所有非表格叶控件中必须有且仅有 1 个，身份精确为 `dbname == "TimeStamp"`、
   `uitype` 为已实测的 `textbox` 或 `hiddenbox`、`value` 为非空字符串且无控制符/首尾空白；作为该次页面的
   `b_f_sv_TimeStamp` 提交值。缺失、重复、大小写/空白变体、错误 `uitype`、非字符串/空值或额外
   `timestamp` 形状一律 `502 upstream_error`，不猜测、不任意忽略。
3. 两次读取的非令牌表单对账：分别确认根/叶令牌在重建表单中各恰有一条且值等于该次页面采集值；
   移除这两个确切条目后，其余表单条目按顺序与值必须完全一致。最终表单提交第二次读取（最新）
   的根/叶令牌，不删除字段、不用旧值。未知差异（含备注、明细/物流网格、表头字段、地址行以外
   任意键）仍 `409 state_conflict` 零提交。
4. 同一页面周期内的字段保真由整单重建器逐字段校验：仅接受有浏览器实测依据的叶控件取值规则
   （普通输入缺 value→空串；`textlabel` 仅非空 defvalue；`nullspace/button` 跳过；分组/包装/
   重复/未知形态拒绝），地址行按列名替换指定三列并保留非地址行与全部其他字段。跨两次读取不
   比较原始页面整树（易变布局与 Details/Modify 展示差异不是业务冲突），只比较重建后的提交表单
   并各自校验稳定合同投影。

### 4.4 写后回读与通知/审计边界

- 保存 POST 仅发一次；HTTP 200 后立即用同一保存会话读取合同详情页，要求：客户归属一致、
  跨页稳定合同投影（`contract_revision`）与写前相等、`addresslist` 唯一占用行及八列结构可解析、
  `addressId` 和 `Areaid` 与来源一致、五项快照与备注逐字段一致、无未知额外列。满足才核销
  `.pending` 并返回 `200`；否则保留待核并返回相应明确错误（`502 readback_mismatch` /
  `upstream_uncertain` 等）。非 200/超时不做内联回读，直接返回不确定类错误并保留待核。
- 审计落两处：提交账本（request_id、请求/目标摘要、阶段、是否尝试、错误码、时间，无 PII）与
  structured `tracing` 日志（事件名、ord、customer_id、request_id、状态迁移、拒绝阶段/字段名、
  上游 HTTP 状态；绝不记录 token/地址/收件人/原始响应全文）。`GET .../{request_id}` 可查账本。
- 通知不由网关发送也不能由网关核验；部署前把通知接收人限定为 bridge，写后由调用方/运维按
  ERP 合同详情“通知信息”人工核对。网关响应成功只代表地址与已证明合同投影的回读结论。

## 5. 测试与验收矩阵

- 输入校验：未知/重复 JSON 键、非 UUID、0/前导零 ord/customer、非法地址/版本格式、客户不符、
  缺少 `expected_*`；任何拒绝零上游提交。
- 字段保真：真实三列可保存形态、八列页面模型/`receiver` linkbox/空白哨兵、整单其他字段（表头、
  自定义字段、明细/物流网格）原样保留、未知/畸形控件拒绝。
- addressId/联系人关系：列表 -> 冻结快照 -> 表单三列 -> 详情回读全链路匹配；地址版本任一字段
  变化 `409 address_changed`；写后篡改 `addressId/Areaid/receiver` 或快照回读失败。
- token 差异/未知差异：两次读取根/叶令牌变化放行且提交第二次最新值；叶缺失/重复/错误 uitype/
  大小写变体/畸形值拒绝；非令牌表单字段任一变化（remark/明细等）409 零提交。
- 幂等/超时：同 request_id 同摘要永不重发；不同摘要 409；超时保留 pending、GET 核销后同请求
  只读成功；重启后账本与 failed/unknown 保守行为；零提交同址幂等。
- 锁与 detail-fields 竞争：改址持锁/待核期间 `detail-fields` 409 零上游；明细写入期间新改址
  409 零上游；模拟器/旧路由共享 pending 仍可读 GET 核销；重启保留。
- 真实证据边界只写文档声明，不新增真实 ERP 访问；本机回环默认二进制跑新 formal 回环脚本，
  `cargo fmt --check`、`cargo test --locked`、两种特性 clippy、既有 loopback/manual_address/
  order_smoke 与新回环脚本全部通过。

## 6. 自检清单

- [x] 保留 `detail-fields` 与共享 `Slot`/完成账本/旧路由，不破坏并行更改；新路由隔离实现。
- [x] 采用有真实浏览器证据的 Modify 整单路线，不假定窄接口存在。
- [x] 只接受地址选择与版本参数，不接受客户端任意整单字段；三列序列化与 `receiver` hidden 值一致。
- [x] 明确 company=4787 仅同值观测边界，代码按合同 `Company` 与请求客户严格绑定。
- [x] 根/叶动态令牌显式收集、形状白名单、最新值提交；未知差异和叶令牌异常 fail closed。
- [x] 区分同页稳定字段重建与跨读动态令牌；记录 E2E 固定字段/自定义字段/通知观测与未观测边界。
- [x] 快照/版本/并发冲突、写后读回、共享锁与 pending、幂等键/不重试、审计、授权、部署门禁齐备。
- [x] 唯一真实写入不重放，凭据和真实收件 PII 不进入日志/文件/代码。

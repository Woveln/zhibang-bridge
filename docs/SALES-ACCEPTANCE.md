# 销售开单接口验收

|优先级|现有入口|下一步与失败处理|
|---|---|---|
|P0 创建|POST /v1/openapi/sale/contract/add|增加按请求 UUID 持久化单发与查询。Data=null、断线或重启转待核。需原生回执或审计流水绑定合同与客户。|
|P0 对账|移动 billlist.asp 与 OpenAPI sales/contract/detail|合同号完整分页精确匹配，另按 datatype=tel 和客户数字 ord 交叉核对。重号、异客或审批变化转人工。|
|P0 地址|客户 shipping-addresses 与合同 shipping-address|列表仅供选址。合同读取看 shipping.read。写入需可靠归属、条件保存和独立整单回读。未选跳过，冲突停写。|
|P0 明细|detail-fields，隔离 detail-submissions|按行 Id、原值和版本核对 4102、4089、4090 至 4093、4023。验证重排、同品拆赠、零值、人工修改和重启。歧义行待核。4637 停用。|
|P1 精度|新增 contractList 字符串及详情 Unit 数字键|销售端按主单位换算，验证数量两位、整数分单价和总额。无法保额时建单前拒绝。智邦实际精度待测。|
|P1 字段|新增与详情|核对票据、税率、折扣、政策、交付、备注、账期及普通、促销、样品、赠送。缺字段或截断转待核。|
|P1 档案|移动客户与商品、单位组、price-schemes、fields 选项、logistics-companies|分别验证读取身份、空集合、权限拒绝及失效选项。|

## 隔离联调

仓根执行 cargo build --locked --features shipping-simulator 后执行 python3 -B tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge --serve。使用首行 manifest 中的 bridge 与 Bearer token。合成客户 7 有两址，合同 48 初始空址。GET /v1/contracts/capabilities 核对 environment=simulator、create.mode=receipt_ord、shipping.list、shipping.read 和 shipping.write_guard=atomic_version。

GET /v1/customers/7/shipping-addresses 取第一行，GET /v1/contracts/48/shipping-address 核对已冻结合同版本。PUT 同一地址路径传 customer_id、address_id、expected_address_version、expected_contract_version。独立 GET 后用最新版本改选第二址。以下依次为 healthz 节选、空址 GET 200、PUT 与回读 200、改选 409。

    {"features":{"shipping_addresses":{"approval_submission_enabled":false,"contract_read_enabled":true,"contract_version":"shipping-addresses/v1","observation_enabled":true,"read_enabled":true,"simulator":true,"trusted_creation_enabled":false,"write_enabled":true}}}

    {"ok":true,"ord":48,"customer_id":7,"contract_version":"TS-48-1","shipping_address":null}

    {"ok":true,"ord":48,"customer_id":7,"contract_version":"rd01c7986bba6088e23f5273b46873b22","shipping_address":{"address":"示例路 1 号","mobile":"13800000000","phone":null,"postal_code":"310000","recipient":"张三"}}

    {"ok":false,"error":{"code":"address_conflict","hint":null,"message":"目标合同已有不同或部分人工收货信息（或备注），拒绝覆盖；未提交写入"}}

## 运维

本批无库迁移。合同读取默认关闭，启用条件见 API.md。全局鉴权涉及既有客户端，先核对调用方。详情页锁与释放行为需现场窗口核实。回退关闭合同读取并恢复原镜像和配置，保留状态目录和待核记录。

三列引用表单 addressId、receiver、Areaid 仅在本地合成上游验证。正式写入（主 PUT 与 /manual）当前恒关闭：未确认提交无法安全核销，超时或结果不明将永久阻断该合同，写开关与手动开关均不能开启。重新评估开放前缺少的条件：逐次提交回执或等效回执（可归因同一次写入）、条件保存或排他锁证据、真实成功回执、地址来源绑定和跨渠道回读。两次页面读取之间可检测变化，最终读取至保存之间仍需上游保护。超时后匹配同文地址保留待核。

### 隔离模拟器经办人选址

执行 `cargo build --features shipping-simulator --locked` 后运行 `python3 -B tools/shipping-loopback/manual_address.py target/debug/zhibang-bridge`（隔离回环二进制，显式 `--shipping-simulator`，仅连 127.0.0.1）。追加 `--serve` 在本机启动合成环境，首行 JSON 提供临时连接参数，客户 7 有两个地址，合同 48 初始空址。详见 API.md 的 `/shipping-address/manual`。

正式手动改址已关闭：与主写入入口一致，正式保存回执无逐次令牌，未确认提交无法安全核销，普通构建即使 `ZB_SHIPPING_MANUAL_ENABLED=1` 也恒返回 `500 config_error`。重新开放需先取得条件保存或排他锁证据、逐次提交回执、地址来源绑定与跨渠道回读，并解决未确认提交的安全核销。

全局令牌优先于列表专用令牌。所有写入进程需使用相同的智邦源地址和持久目录。`detail-fields` 每次提交前也要取得合同文件锁，目录需支持写入、互斥锁和同步。请求结束时释放文件锁。改址结果未知时，待核记录会持续阻止同单改址和明细补写，包括重启或关闭手动开关后。普通构建 GET 仅供对账，待核记录需保留。由经办人对照合同、客户、地址五项、明细和保存审计，记录处理结论后交运维复核。当前版本缺少人工核销入口。智邦页面锁需在现场分别核实同址返回、冲突退出、保存成功和中断后的释放情况。

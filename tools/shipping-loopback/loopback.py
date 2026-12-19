#!/usr/bin/env python3
"""收货地址契约离线回环联调入口（模拟智邦 ERP + 带模拟器标志的 Bridge）。

用途：
  * 自测：启动本机假智邦（HTTP 回环）+ 用 `--features shipping-simulator` 构建的
    zhibang-bridge 进程，跑一遍正常/冲突/错误/创建回执链路，全部断言通过才退出 0；
  * 常驻：`--serve` 打印一行 JSON manifest 后保持运行，供其它本机进程按
    ZHIBANG_URL / bridge 地址做隔离联调（仍只连接本机假上游）。

严格边界：
  * 不会访问任何真实智邦地址；Bridge 用 --shipping-simulator 启动时也会硬校验
    ZB_BASE_URL 必须是 127.0.0.1/::1；
  * 假上游使用合成页面夹具，不代表生产页面结构/可保存列；真实进程收货地址
    读取与写入仍被 Bridge 硬禁用。

运行：
  cargo build --features shipping-simulator
  python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge
  python3 tools/shipping-loopback/loopback.py --bridge target/debug/zhibang-bridge --serve
"""

import argparse
import base64
import hashlib
import datetime
import uuid
from decimal import Decimal, ROUND_HALF_UP, InvalidOperation
import json
import os
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CUSTOMER_ADDRESSES_PATH = "/SYSN/view/store/sent/sendaddresslist.ashx"
CONTRACT_MODIFY_PATH = "/SYSN/view/sales/contract/contract.ashx"
CONTRACT_DETAILS_PATH = "/SYSN/view/sales/contract/ContractDetails.ashx"
CONTRACT_ADD_PATH = "/webapi/v3/sale/contract/add"
CONTRACT_DETAIL_API_PATH = "/webapi/v3/sales/contract/detail"
CONTRACT_LIST_MOBILE_PATH = "/sysa/mobilephone/salesmanage/contract/billlist.asp"
API_LOGIN_PATH = "/webapi/v3/ov1/login"
LOGISTICS = '/SYSN/view/store/sent/ExpressCompany.ashx'
CUSTOMERS = '/sysa/mobilephone/salesmanage/custom/list.asp'
PRODUCTS = '/sysa/mobilephone/salesmanage/product/billlist.asp'
CUSTOMER_NAMES = {7: '样例客户', 8: '样例客户B'}


def decode_ord_mask(value):
    """Decode the real ERP PW2_ reversed-decimal ord query value."""
    if not value.startswith('PW2_'):
        return None
    try:
        digits = base64.b64decode(value[4:], validate=True).decode('ascii')[::-1]
        if not digits.isdigit() or str(int(digits)) != digits:
            return None
        return int(digits)
    except (ValueError, UnicodeDecodeError):
        return None


def catalog_table(path, payload):
    filters = {item['id']: item['val'] for item in payload['datas']}
    size, index = int(filters.get('pagesize', 50)), int(filters.get('pageindex', 1))
    if size <= 0 or index <= 0:
        raise ValueError('bad pagination')
    query = str(filters.get('searchKey', '')).strip().casefold()
    if path == CUSTOMERS:
        columns = ['customer_id', 'customer_name', 'customer_code', 'customer_category', 'address']
        wanted = str(filters.get('telord', ''))
        rows = [[cid, name, 'C00%d' % cid, '模拟客户', '档案地址%d' % cid]
                for cid, name in CUSTOMER_NAMES.items() if wanted in ('', str(cid))]
    else:
        columns = ['product_id', 'product_code', 'product_name', 'product_model', 'unit', 'price',
                   'minimum_quantity', 'quantity_multiple', 'stock', 'auxiliary_unit', 'freight',
                   'archive_unit_id', 'archive_units', 'archive_unit_prices', 'ord', 'unitjb', 'units', 'unitPrices']
        company = str(filters.get('company', ''))
        ids = str(filters.get('ords', '')).split(',')
        rows = []
        price = {'7': 90, '8': 100, '': 110}.get(company)
        if price and (ids == [''] or '1' in ids):
            rows.append([1, 'P001', '模拟商品1', 'M1', '箱', price, 1, 1, 120, '件', 0,
                         107, json.dumps({107: '箱', 106: '件'}), json.dumps({107: price, 106: price // 10}),
                         1, 7, json.dumps({7: '箱', 6: '件'}), json.dumps({7: price, 6: price // 10})])
    rows = [row for row in rows if any(query in str(v).casefold() for v in row[:3])]
    start = (index - 1) * size
    table = {'cols': [{'id': key} for key in columns], 'rows': rows[start:start + size],
             'page': {'pageindex': index, 'pagesize': size, 'recordcount': len(rows)}}
    return {'header': {'status': 0}, 'body': {'source': {'type_': 'table', 'table': table}}}

BRIDGE_TOKEN = "loopback-bridge-token"
FIELD_SEP = "\u0001\u0003"
ROW_SEP = "\u0002\u0004"

ADDRESS_HEADERS = [
    {"dbname": "id", "title": "id", "display": "hidden"},
    {"dbname": "receiver", "title": "收货人"},
    {"dbname": "mobile", "title": "手机"},
    {"dbname": "phone", "title": "固定电话"},
    {"dbname": "AllAddress", "title": "收货地址"},
    {"dbname": "zip", "title": "邮编"},
    {"dbname": "DeliveryRemark", "title": "备注"},
]

CONTRACT_ADDRESS_COLUMNS = [
    "addressId",
    "receiver",
    "mobile",
    "phone",
    "AllAddress",
    "zip",
    "DeliveryRemark",
    "Areaid",
]
CONTRACT_ADDRESS_HEADERS = [
    {"dbname": "addressId", "title": "addressId", "cansave": True},
    {"dbname": "receiver", "title": "收件人姓名", "cansave": True},
    {"dbname": "mobile", "title": "收件人手机", "cansave": True},
    {"dbname": "phone", "title": "收件人电话", "cansave": True},
    {"dbname": "AllAddress", "title": "收件人地址", "cansave": True},
    {"dbname": "zip", "title": "邮编", "cansave": True},
    {"dbname": "DeliveryRemark", "title": "备注", "cansave": True},
    {"dbname": "Areaid", "title": "Areaid", "cansave": True},
]
CONTRACT_LINE_COLUMNS = ["id", "num1"]

BLANK_CONTRACT_ADDRESS = ["0", "", "", "", "", "", "", "0"]


def address_row(raw_id, recipient, mobile, phone, address, postal_code, remark=""):
    return [
        raw_id,
        recipient,
        mobile,
        phone,
        address,
        postal_code,
        remark,
    ]


def capabilities(base):
    req = urllib.request.Request(base + '/v1/contracts/capabilities', headers={'Authorization': 'Bearer ' + BRIDGE_TOKEN})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=5) as response:
        assert response.headers['Cache-Control'] == 'no-store'
        doc = json.load(response)
    assert uuid.UUID(doc['instance']).version == 4 and doc['create']['mode'] == 'receipt_ord'
    assert doc['detail']['write_guard'] == 'none'
    assert doc['shipping']['write_guard'] == 'atomic_version'
    assert doc['shipping']['proof_ref'] == 'loopback/shipping/atomic/v1'
    expiry = datetime.datetime.fromisoformat(doc['expires_at'].replace('Z', '+00:00'))
    assert 285 < expiry.timestamp() - time.time() <= 301
    return doc


def opaque(text):
    return base64.urlsafe_b64encode(hashlib.sha256(text.encode()).digest()).decode().rstrip('=')


def save_conflict(contract, addresses, field):
    customer = contract['customer_id']
    if field('__customer') != str(customer):
        return 'customer_mismatch'
    if (field('__billsavetimestamp') != contract['savetimestamp']
            or not field('__commit_version') or field('__commit_version') == contract['savetimestamp']):
        return 'state_conflict'
    if contract['address_rows'] != [blank_contract_address()]:
        return 'address_conflict'
    if field('__completion') == '1' and not field('__address'):
        if parse_form_table(field('b_f_sv_addresslist')) != (CONTRACT_ADDRESS_COLUMNS, contract['address_rows']):
            return 'address_conflict'
        return None
    rows = [row for row in addresses.get(customer, []) if 'sa_' + opaque(
        f'shipping-address-id-v1|{customer}|{row[0]}') == field('__address')]
    if len(rows) != 1:
        return 'address_changed'
    values = [value.strip() for value in rows[0][1:6]]
    canonical = dict(v=1, customer_id=customer, address_id=field('__address'), is_default=None,
                     recipient=values[0] or None, mobile=values[1] or None, phone=values[2] or None,
                     address=values[3] or None, postal_code=values[4] or None)
    version = 'v1_' + opaque(json.dumps(canonical, sort_keys=True, ensure_ascii=False, separators=(',', ':')))
    if version != field('__address_version'):
        return 'address_changed'
    if parse_form_table(field('b_f_sv_addresslist')) != (CONTRACT_ADDRESS_COLUMNS, [['0', *values, '', '0']]):
        return 'address_conflict'
    return None


FREIGHT = 'sysIcusIInheritIdIidI4091'


def creation_object(pairs):
    seen = set()
    for key, _ in pairs:
        name = key.strip().casefold()
        if name in seen or name in ('initial_freight', 'source', 'contract_version'):
            raise ValueError()
        if name.endswith('4091') and key != FREIGHT:
            raise ValueError()
        seen.add(name)
    if any(key == FREIGHT and not isinstance(value, str) for key, value in pairs):
        raise ValueError()
    return {key: str(value) if isinstance(value, Decimal) else value for key, value in pairs}


def contract_items(raw, capture=False):
    items = json.loads(raw, parse_float=Decimal if capture else str,
                       object_pairs_hook=creation_object if capture else None) if isinstance(raw, str) else raw
    if not isinstance(items, list) or not items:
        raise ValueError()
    total = Decimal(0)
    sources = []
    for item in items:
        if not isinstance(item, dict):
            raise ValueError()
        if capture:
            if any(key.strip().casefold() in ('id', 'ord') and key not in ('Id', 'Ord') for key in item):
                raise ValueError()
            sources.append('explicit' if FREIGHT in item else 'system')
        unit = item['productUnitName']
        qty, price, discount = (Decimal(str(item[k])) for k in ('Num', 'Price', 'Concessions'))
        if not all(v.is_finite() and 0 <= v < 10**12 for v in (qty, price, discount)) or not qty or item['Discount'] != 1:
            raise ValueError()
        net = (price * qty).quantize(Decimal('0.01'), rounding=ROUND_HALF_UP) - discount
        if net < 0 or unit not in ('箱', '件'):
            raise ValueError()
        total += net
        item.update(Title=item['ProductName'], Order1=item['ProductCode'], Type1=item.get('ProductType', ''),
                    UnitName=unit, Unit={'箱': 107, '件': 106}[unit], num1=item['Num'],
                    priceAfterTax=item['Price'], concessions=str(discount), InvoiceType=item['InvoiceTypeName'],
                    Intro=item.get('Intro', ''), IsGift='是' if item.get('IsGift') else '否')
        del item['Concessions']
        if 'Points' in item:
            item['Jf'] = str(item['Points'])
        # 模拟上游建单时产生的字段，详情回读不对缺键或 null 兜底。
        for suffix, value in [('4091', '0'), ('4093', '0'), ('4103', str(net) if net else '0'),
                              ('4955', str(price) if price else '0'), ('4962', str(net) if net else '0')]:
            key = 'sysIcusIInheritIdIidI' + suffix
            if key in item and not isinstance(item[key], str):
                raise ValueError()
            item.setdefault(key, value)
    return items, format(total, 'f'), tuple(sources)


def blank_contract_address():
    return list(BLANK_CONTRACT_ADDRESS)


class LoopbackState:
    def __init__(self):
        self.lock = threading.RLock()
        self.addresses = {
            7: [
                address_row("101", "张三", "13800000000", "", "示例路 1 号", "310000", "样例备注"),
                address_row("102", "李四", "13900000000", "010-0", "示例路 2 号", "100000"),
            ],
            8: [
                address_row("108", "王五", "13700000000", "", "示例路 8 号", "200000"),
            ],
        }
        self.contracts = {}
        self.string_line_fixture = False
        self.omit_freight_unit = False
        self.release_slow_save = threading.Event()
        self.next_ord = 49
        self.next_line_id = 65
        self.save_mode = None
        # 生产实测（Ord=132，2026-12-19 只读诊断）：Modify 页每次读取都重新生成根
        # savetimestamp 与叶字段 TimeStamp。默认关闭以保持既有回环语义；正式改址
        # 回环（manual_address.py）开启，验证网关容忍每读必变令牌且提交最新值。
        self.volatile_modify_tokens = False
        self.counters = {
            "web_login": 0,
            "api_login": 0,
            "list_get": 0,
            "list_post": 0,
            "contract_get": 0,
            "contract_save": 0,
            "contract_add": 0,
            "contract_lookup": 0,
            "contract_detail": 0,
        }
        self.save_counts = {}
        self.detail_applied = {}
        self.corrupted_header_fields = []
        self.corrupted_contractlist = []
        # 预置一张合同：ord=48，客户 7，空地址表。
        self.contracts[48] = self._new_contract(48, "LOOPBACK-48", 7, "样例客户", "保留的表头备注")

    def _new_contract(self, ord_value, number, customer_id, customer_name, remark):
        return {
            "ord": ord_value,
            "number": number,
            "customer_id": customer_id,
            "customer_name": customer_name,
            "approval": "无需审批",
            "uistate": "modify",
            "remark": remark,
            "total": "0",
            "savetimestamp": "TS-%s-1" % ord_value,
            "timestamp_seq": 1,
            "address_rows": [blank_contract_address()],
            "contract_rows": [["64", "2"]],
            "columns": CONTRACT_LINE_COLUMNS,
        }

    def create_contract(self, number, customer_id, customer_name, remark, payload, items, total):
        while self.next_ord in self.contracts:
            self.next_ord += 1
        ord_value = self.next_ord
        self.next_ord += 1
        self.contracts[ord_value] = self._new_contract(
            ord_value, number, customer_id, customer_name, remark
        )
        contract = self.contracts[ord_value]
        for item in items:
            item.update(Id=self.next_line_id, Ord=ord_value)
            if self.string_line_fixture:
                item['Id'] = str(item['Id'])
                for suffix, value in [('4102', '正常'), ('4023', '模拟原物流'), ('4089', ''), ('4090', '')]:
                    item.setdefault('sysIcusIInheritIdIidI' + suffix, value)
            self.next_line_id += 1
        contract['details'] = {k: v for k, v in payload.items() if k not in ('contractList', 'addresslist')}
        contract['details'].update(Title=payload.get('Title', ''), Money1=total, FkDays='0',
                                   Intro2=remark, Intro4=payload.get('DeliveryAddress', ''),
                                   Intro5=payload.get('DeliveryWay', ''), contractlist=items)
        contract['total'] = str(total)
        contract['columns'] = sorted({'sysIcusIInheritIdIidI4102', 'sysIcusIInheritIdIidI4023'}.union(*(line.keys() for line in items)))
        contract['contract_rows'] = [[str(line.get(k, '')) for k in contract['columns']] for line in items]
        return contract

    def next_timestamp(self, contract):
        contract["timestamp_seq"] += 1
        contract["savetimestamp"] = "TS-%s-%s" % (contract["ord"], contract["timestamp_seq"])
        return contract["savetimestamp"]

    def next_modify_tokens(self, contract):
        """每次 Modify 读取都重新生成的一对动态令牌（对齐生产 Ord=132 只读实测）。

        根 savetimestamp 与叶字段 TimeStamp 同源递增但取值不同；浏览器保存提交
        当次页面的最新值，网关正式路径同样提交第二次读取的令牌。
        """
        root_token = self.next_timestamp(contract)
        contract["modify_stamp"] = "MTS-%s-%s" % (contract["ord"], contract["timestamp_seq"])
        return root_token, contract["modify_stamp"]

    def save_count_for(self, ord_value):
        return self.save_counts.get(ord_value, 0)


def contract_page_root(contract):
    rows = [list(row) for row in contract["address_rows"]]
    fields = [
        {
            "dbname": "Company",
            "title": "关联主客户",
            "value": str(contract["customer_id"]),
        },
    ]
    if not contract.get('omit_approval', False):
        fields.extend([
            {
                "dbname": "SpStatus",
                "title": "审批状态",
                "value": contract["approval"],
            },
            {"dbname": "CurSp", "value": contract.get('approver', '')},
        ])
    # 跨页稳定业务字段白名单（生产 Ord=132 实证）：合同版本摘要跟踪这些字段。
    fields.extend([
        {"dbname": "Htid", "title": "合同编号", "value": contract['number']},
        {"dbname": "Title", "title": "合同名称",
         "value": contract.get('title', contract.get('details', {}).get('Title', ''))},
        {"dbname": "Money1", "title": "合同金额", "value": str(contract.get("total", "0"))},
        {"dbname": "FkDays", "title": "付款天数", "value": contract.get('fkdays', '0')},
        {"dbname": "Intro2", "title": "备注2", "value": contract.get('intro2', '')},
    ])
    fields.extend([
        {
            "dbname": "total",
            "title": "合同金额",
            "value": str(contract.get("total", "0")),
        },
        {
            "dbname": "remark",
            "title": "备注",
            "value": contract["remark"],
        },
        {"dbname": "addresslist", "uitype": "listview"},
        {"dbname": "contractlist", "uitype": "listview"},
    ])
    return {
        "ord": contract['ord'],
        "uistate": contract["uistate"],
        "uistatetext": "修改" if contract["uistate"] == "modify" else "查看",
        "savetimestamp": contract["savetimestamp"],
        "groups": [
            {
                "fields": fields
            }
        ],
        "layers": [
            {
                "children": [
                    {
                        "id": "addresslist",
                        "headers": CONTRACT_ADDRESS_HEADERS,
                        "rows": rows,
                    },
                    {
                        "id": "contractlist",
                        "headers": [
                            {"dbname": 'id' if name == 'Id' else name, "cansave": True,
                             **({'source': {'options': [{'v': '正常'}, {'v': '赠送'}, {'v': '促销'}]}}
                                if name == 'sysIcusIInheritIdIidI4102' else {})}
                            for name in contract['columns']
                        ],
                        "rows": [list(row) for row in contract["contract_rows"]],
                    },
                ]
            }
        ],
    }


def parse_form_table(raw):
    if raw is None:
        return None
    blocks = raw.split(ROW_SEP)
    if not blocks:
        return None
    columns = blocks[0].split(FIELD_SEP)
    rows = []
    for block in blocks[1:]:
        if block == "":
            continue
        rows.append(block.split(FIELD_SEP))
    return columns, rows


def json_bytes(value):
    return json.dumps(value, ensure_ascii=False).encode("utf-8")


class LoopbackHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        return

    @property
    def state(self):
        return self.server.loopback_state

    def _read_body(self):
        length = int(self.headers.get("Content-Length", "0") or "0")
        if length <= 0:
            return b""
        return self.rfile.read(length)

    def _send(self, status, body=b"", content_type="application/json; charset=utf-8", headers=None):
        if isinstance(body, str):
            body = body.encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        if headers:
            for key, value in headers.items():
                self.send_header(key, value)
        self.end_headers()
        if body:
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                # 超时场景客户端会先断开连接，模拟上游响应丢弃属预期。
                pass

    def _send_json(self, status, value):
        self._send(status, json_bytes(value), "application/json; charset=utf-8")

    def do_GET(self):
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        query = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
        if path == CUSTOMER_ADDRESSES_PATH:
            self._handle_address_list_page(query)
            return
        if path in (CONTRACT_MODIFY_PATH, CONTRACT_DETAILS_PATH):
            if len(query.get('ord', [])) == 1:
                decoded = decode_ord_mask(query['ord'][0])
                if decoded is not None:
                    query['ord'] = [str(decoded)]
            self._handle_contract_get(query)
            return
        if path == LOGISTICS:
            self._send(200, '<script>window.PageInitParams[0]={"listview":{"id":"MainList","viewstate":"GZ$loopback-logistics","headers":[],"rows":[]}};</script>', 'text/html; charset=utf-8')
            return
        if path.lower() == '/sysa/product/content.asp':
            if query.get('ord') != ['1']:
                self._send_json(404, {'Msg': 'unknown product'})
                return
            self._send(200, '<table><tr><th>单位分组</th><th>单位</th><th>换算比例</th><th>采购主单位</th><th>停用</th></tr>'
                       '<tr><td>数量组</td><td>箱</td><td>1</td><td>是</td><td>否</td></tr>'
                       '<tr><td>数量组</td><td>件</td><td>0.1 箱</td><td></td><td>否</td></tr></table>',
                       'text/html; charset=utf-8')
            return
        if path == "/health":
            self._send_json(200, {"status": "ok", "service": "shipping-loopback-mock"})
            return
        # 价格方案镜像等启动期只读抓取：返回结构不完整的空页即可跳过，不阻塞回环启动。
        self._send(200, "<html><body></body></html>", "text/html; charset=utf-8")

    def do_POST(self):
        parsed = urllib.parse.urlparse(self.path)
        path = parsed.path
        query = urllib.parse.parse_qs(parsed.query, keep_blank_values=True)
        body = self._read_body()
        if path == CUSTOMER_ADDRESSES_PATH:
            self._handle_address_list_ajax(query, body)
        elif path in (CONTRACT_MODIFY_PATH, CONTRACT_DETAILS_PATH):
            if len(query.get('ord', [])) == 1:
                decoded = decode_ord_mask(query['ord'][0])
                if decoded is not None:
                    query['ord'] = [str(decoded)]
                    parsed = parsed._replace(query=urllib.parse.urlencode(query, doseq=True))
                    self.path = urllib.parse.urlunparse(parsed)
            self._handle_contract_save(body)
        elif path == "/sysn/view/init/login.ashx":
            with self.state.lock:
                self.state.counters["web_login"] += 1
            self._send_json(200, {"result": 0, "message": "0123456789abcdef"})
        elif path == "/SYSA/checkin2.asp":
            self._send(
                200,
                "登录成功",
                "text/html; charset=utf-8",
                headers={"Set-Cookie": "ZBCCSN=loopback-cookie; Path=/"},
            )
        elif path == API_LOGIN_PATH:
            with self.state.lock:
                self.state.counters["api_login"] += 1
            # 合成客户端使用随机非空测试口令，仅验证协议形态。
            try:
                data = json.loads(body)['datas']
                fields = {entry['id']: entry['val'] for entry in data}
                valid = (len(fields) == len(data) == 3 and all(
                    isinstance(fields[k], str) and fields[k].startswith('txt:') and fields[k][4:].strip()
                    for k in ('user', 'password', 'serialnum')
                ) and fields['user'] in ('txt:loopback-api', 'txt:review117')
                    and len(fields['serialnum'][4:]) == 16)
            except (ValueError, TypeError, KeyError):
                valid = False
            header = {'status': 0, 'session': 'loopback-api-session'} if valid else {'status': 1, 'message': 'invalid mock login'}
            self._send_json(200, {'header': header})
        elif path == LOGISTICS and query.get('jax') == ['zb']:
            columns = ['id', 'sort1', 'creditCode', 'gate1', 'isStop', 'Stoptxt']
            self._send_json(200, {'headers': [{'dbname': k, 'title': k} for k in columns],
                                  'rows': [[1, '模拟物流', '', 1, 0, '启用']],
                                  'page': {'recordcount': 1, 'pagesize': 500, 'pageindex': 1, 'pagecount': 1}})
        elif path in (CUSTOMERS, PRODUCTS):
            try:
                result = catalog_table(path, json.loads(body))
            except (ValueError, KeyError, TypeError):
                result = {'header': {'status': 1, 'message': 'invalid catalog request'}}
            self._send_json(200, result)
        elif path == CONTRACT_ADD_PATH:
            self._handle_contract_add(body)
        elif path == CONTRACT_DETAIL_API_PATH:
            self._handle_contract_detail_api(body)
        elif path == CONTRACT_LIST_MOBILE_PATH:
            self._handle_contract_list_mobile(body)
        else:
            self._send_json(404, {"Code": 404, "Msg": "loopback mock: unsupported path"})

    def _handle_address_list_page(self, query):
        company = query.get("company", [""])[0]
        with self.state.lock:
            self.state.counters["list_get"] += 1
            exists = company.isdigit() and int(company) in self.state.addresses
        if not exists:
            self._send_json(404, {"Message": "unknown customer"})
            return
        page = {
            "listview": {
                "id": "MainList", "keyfield": "id",
                "viewstate": "GZ$loopback-%s" % company,
                "headers": [],
                "rows": [],
            }
        }
        html = "<html><script>window.PageInitParams[0]=%s;</script></html>" % json.dumps(
            page, ensure_ascii=False
        )
        self._send(200, html, "text/html; charset=utf-8")

    def _handle_address_list_ajax(self, query, body):
        company = query.get("company", [""])[0]
        jax = query.get("jax", [""])[0]
        if jax != "zb":
            self._send_json(400, {"Message": "missing jax=zb"})
            return
        if not company.isdigit():
            self._send_json(400, {"Message": "invalid company"})
            return
        customer_id = int(company)
        form = urllib.parse.parse_qs(body.decode("utf-8"), keep_blank_values=True)
        pageindex = 1
        raw_page_info = form.get("__ListViewPageInfo", [""])[0]
        if raw_page_info:
            try:
                pageindex = int(json.loads(raw_page_info).get("pageindex", 1))
            except Exception:
                pageindex = 1
        with self.state.lock:
            self.state.counters["list_post"] += 1
            rows = [list(row) for row in self.state.addresses.get(customer_id, [])]
        page_size = 500
        start = max(0, pageindex - 1) * page_size
        page_rows = rows[start : start + page_size]
        pagecount = (len(rows) + page_size - 1) // page_size
        response = {
            "headers": ADDRESS_HEADERS,
            "rows": page_rows,
            "page": {
                "recordcount": len(rows),
                "pagesize": page_size,
                "pageindex": pageindex,
                "pagecount": pagecount,
            },
        }
        self._send_json(200, response)

    def _handle_contract_get(self, query):
        ord_text = query.get("ord", [""])[0]
        try:
            ord_value = int(ord_text)
        except ValueError:
            self._send_json(404, {"Msg": "bad ord"})
            return
        with self.state.lock:
            self.state.counters["contract_get"] += 1
            contract = self.state.contracts.get(ord_value)
            if contract is None:
                self._send_json(404, {"Msg": "contract not found"})
                return
            # 构造「两次写前复读之间发生真实业务变化」的回环场景：第 N 次 Modify
            # 读取时改变备注（业务字段、不在跨页稳定版本白名单，只能被表单对账
            # 拦下）。只在 Modify 读取上递减，Details 读取不消耗。
            pending = contract.get('change_remark_after_read')
            if pending is not None and query.get('view', [''])[0] == 'Modify':
                if pending <= 1:
                    del contract['change_remark_after_read']
                    contract['remark'] = '复读业务变化'
                else:
                    contract['change_remark_after_read'] = pending - 1
            root = contract_page_root(contract)
            for field in root['groups'][0]['fields']:
                if field['dbname'] in contract.get('web_override', {}):
                    field['value'] = contract['web_override'][field['dbname']]
            if contract.pop('change_after_read', False):
                contract['address_rows'] = [['0', *self.state.addresses[7][1][1:6], '', '0']]
                self.state.next_timestamp(contract)
            if self.state.volatile_modify_tokens and query.get('view', [''])[0] == 'Modify':
                # 生产实测（Ord=132，2026-12-19 只读诊断）：Modify 页每次读取都重新
                # 生成根 savetimestamp 与叶字段 TimeStamp（页面模型 uitype=textbox）；浏览器保存
                # 提交当次页面的最新值。Details 页（无 view=Modify）未见该行为，
                # 保持确定性，不猜测。
                root_token, leaf_token = self.state.next_modify_tokens(contract)
                root['savetimestamp'] = root_token
                for field in root['groups'][0]['fields']:
                    if field.get('dbname', '').strip().casefold() == 'timestamp':
                        field['value'] = leaf_token
                        break
                else:
                    root['groups'][0]['fields'].append({
                        'dbname': 'TimeStamp', 'title': '保存令牌',
                        'uitype': 'textbox', 'value': leaf_token,
                    })
        html = "<html><script>window.PageInitParams[0]=%s;</script></html>" % json.dumps(
            root, ensure_ascii=False
        )
        self._send(200, html, "text/html; charset=utf-8")

    def _handle_contract_save(self, body):
        form = urllib.parse.parse_qs(body.decode("utf-8"), keep_blank_values=True)
        field = lambda name: form.get(name, [""])[0]
        ord_values = []
        # 合同保存 POST 走 /contract.ashx?view=Modify&ord=...；详情页只读，不会 POST。
        query = urllib.parse.parse_qs(
            urllib.parse.urlparse(self.path).query, keep_blank_values=True
        )
        ord_text = query.get("ord", [""])[0]
        try:
            ord_values.append(int(ord_text))
        except ValueError:
            pass
        if not ord_values:
            self._send(200, '<ajaxscript>PopMessage("缺少 ord")</ajaxscript>', "text/html; charset=utf-8")
            return
        ord_value = ord_values[0]
        with self.state.lock:
            contract = self.state.contracts.get(ord_value)
            if contract is None:
                self._send_json(404, {"Msg": "contract not found"})
                return
            mode = self.state.save_mode
            self.state.save_mode = None
            self.state.counters["contract_save"] += 1
            self.state.save_counts[ord_value] = self.state.save_count_for(ord_value) + 1
            if mode in ('redirect', 'redirect_other'):
                location = self.path if mode == 'redirect' else self.state.redirect_target + self.path
                self._send(307, headers={'Location': location})
                return
            if mode == "timeout_no_apply":
                should_sleep = True
                apply_mode = False
            elif mode == "timeout_apply":
                should_sleep = True
                apply_mode = True
            elif mode == "slow_apply":
                should_sleep = True
                apply_mode = True
            else:
                should_sleep = False
                apply_mode = mode not in ("rejected", "duplicate", "uncertain", "readback_mismatch")

            if field("__cmdtag") != "__cmd_change" or field("__msgid") != "SysBillSave":
                self._send(
                    200,
                    '<ajaxscript>PopMessage("无法保存。")</ajaxscript>',
                    "text/html; charset=utf-8",
                )
                return
            if mode == 'race_revision':
                self.state.next_timestamp(contract)
            if mode == 'race_source':
                self.state.addresses[7][1][1] = '变化'
            detail = not field('__commit_version')
            conflict = None if detail else save_conflict(contract, self.state.addresses, field)
            if conflict:
                self._send(409, conflict, 'text/plain')
                return

            completion = field('__completion') == '1' and not detail
            if (detail or completion) and apply_mode:
                columns, rows = parse_form_table(field('b_f_sv_contractlist'))
                expected = ['id' if key == 'Id' else key for key in contract['columns']]
                if (columns != expected or len(rows) != len(contract['contract_rows'])
                        or any(len(row) != len(columns) for row in rows)):
                    self._send(400)
                    return
                if completion:
                    allowed = {'sysIcusIInheritIdIidI' + suffix for suffix in ('4023','4102','4089','4090','4091')}
                    if (field('b_f_sv_remark') != contract['remark'] or any(
                            value != original and name not in allowed
                            for old, new in zip(contract['contract_rows'], rows)
                            for name, original, value in zip(columns, old, new))):
                        self._send(409)
                        return
                    if field('__address'):
                        contract['address_rows'] = parse_form_table(field('b_f_sv_addresslist'))[1]
                        contract['address_row_id'] = str(self.state.next_line_id)
                        self.state.next_line_id += 1
                contract['contract_rows'] = rows
                for item, row in zip(contract.get('details', {}).get('contractlist', []), rows):
                    for name, value in zip(columns, row):
                        if name.startswith('sysIcusIInheritIdIidI'):
                            item[name] = value
                if completion:
                    contract['savetimestamp'] = field('__commit_version')
                    if mode == 'race_after':
                        self.state.next_timestamp(contract)
                    if mode == 'submit_after':
                        contract['approval'] = '待审批'
                        contract['approver'] = '模拟审批人'
                else:
                    self.state.next_timestamp(contract)
                self.state.detail_applied[ord_value] = self.state.detail_applied.get(ord_value, 0) + 1
            elif apply_mode:
                if field("b_f_sv_remark") != contract["remark"]:
                    self.state.corrupted_header_fields.append(ord_value)
                line_table = parse_form_table(field("b_f_sv_contractlist"))
                expected_lines = (
                    ['id' if key == 'Id' else key for key in contract['columns']],
                    [list(row) for row in contract["contract_rows"]],
                )
                if line_table != expected_lines:
                    self.state.corrupted_contractlist.append(ord_value)
                address_table = parse_form_table(field("b_f_sv_addresslist"))
                if address_table is not None:
                    columns, rows = address_table
                    if columns == CONTRACT_ADDRESS_COLUMNS and len(rows) == 1:
                        cells = list(rows[0])
                        while len(cells) < len(CONTRACT_ADDRESS_COLUMNS):
                            cells.append("")
                        contract["address_rows"] = [cells[: len(CONTRACT_ADDRESS_COLUMNS)]]
                        contract['address_row_id'] = str(self.state.next_line_id)
                        self.state.next_line_id += 1
                contract['savetimestamp'] = field('__commit_version')
                if mode == 'race_after':
                    self.state.next_timestamp(contract)

        if mode == 'disconnect_apply':
            self.close_connection = True
            return
        if mode == 'slow_apply':
            self.state.release_slow_save.wait(timeout=4)
        elif should_sleep:
            time.sleep(1.2)

        if mode == "rejected":
            self._send(
                200,
                '<ajaxscript>PopMessage("审批通过后不允许修改")</ajaxscript>',
                "text/html; charset=utf-8",
            )
        elif mode == "duplicate":
            self._send(
                200,
                '<ajaxscript>PopMessage("重复提交")</ajaxscript>',
                "text/html; charset=utf-8",
            )
        elif mode == "uncertain":
            self._send(
                500,
                '{"SystemErrorSign":true,"Message":"GetValue失败 13800000000"}',
                "application/json; charset=utf-8",
            )
        elif mode == "readback_mismatch":
            self._send(200, "保存成功", "text/html; charset=utf-8")
        elif mode == "login_apply":
            self._send(
                302,
                "<html><script src='/sysn/view/init/login.ashx'></script></html>",
                "text/html; charset=utf-8",
            )
        else:
            self._send(200, "保存成功", "text/html; charset=utf-8")

    def _handle_contract_add(self, body):
        try:
            capture = self.state.string_line_fixture
            payload = json.loads(body.decode("utf-8"), object_pairs_hook=creation_object if capture else None)
        except Exception:
            self._send_json(200, {"Code": 300, "Msg": "invalid json"})
            return
        if not isinstance(payload, dict) or not all(isinstance(payload.get(k), str) for k in ('HTId', 'CompanyName')):
            self._send_json(200, {'Code': 300, 'Msg': 'HTId/CompanyName required'})
            return
        number = payload['HTId'].strip()
        customer_name = payload['CompanyName'].strip()
        if not number or not customer_name:
            self._send_json(200, {"Code": 300, "Msg": "HTId/CompanyName required"})
            return
        if 'CompanyId' in payload:
            customer_id = payload['CompanyId']
        else:
            matches = [key for key, name in CUSTOMER_NAMES.items() if name == customer_name]
            if len(matches) != 1:
                self._send_json(200, {'Code': 300, 'Msg': 'CompanyName must match exactly one customer'})
                return
            customer_id = matches[0]
        if type(customer_id) is not int or CUSTOMER_NAMES.get(customer_id) != customer_name:
            self._send_json(200, {"Code": 300, "Msg": "valid CompanyId required"})
            return
        remark = payload.get('Remark', '')
        try:
            items, total, sources = contract_items(payload['contractList'], capture)
            if 'CompanyId' not in payload:
                # Name-only creation models the initial detail before Web form edits.
                defaults = {'4023': '', '4089': '', '4090': '', '4091': '0',
                            '4092': '', '4093': '0', '4102': ''}
                for item in items:
                    for suffix, value in defaults.items():
                        item['sysIcusIInheritIdIidI' + suffix] = value
                    if self.state.omit_freight_unit:
                        del item['sysIcusIInheritIdIidI4090']
            if capture and len(items) != len(sources):
                raise ValueError()
            if not isinstance(remark, str) or number != payload['HTId'] or customer_name != payload['CompanyName']:
                raise ValueError()
        except (ValueError, KeyError, TypeError, InvalidOperation):
            self._send_json(200, {'Code': 300, 'Msg': 'invalid contract'})
            return
        with self.state.lock:
            self.state.counters["contract_add"] += 1
            duplicate = any(c["number"] == number for c in self.state.contracts.values())
            if duplicate:
                self._send_json(200, {"Code": 300, "Msg": "Duplicate contract number"})
                return
            contract = self.state.create_contract(number, customer_id, customer_name, remark, payload, items, total)
            ord_value = contract["ord"]
            data = dict(Ord=ord_value, HTID=number, HTId=number, CompanyName=customer_name, CompanyId=customer_id)
            if capture:
                data.update(contract_version=contract['savetimestamp'], initial_freight=[
                    dict(Id=item['Id'], source=source, value=item[FREIGHT])
                    for item, source in zip(items, sources)])
                contract['creation_snapshot'] = json_bytes(data)
        if 'CompanyId' not in payload:
            self._send(200, '{"Code":200,"Msg":"保存成功","Data":null}'.encode('utf-8'),
                       'application/json; charset=utf-8')
            return
        self._send_json(
            200,
            {
                "Code": 200,
                "Msg": "Mock contract stored",
                "Data": data,
            },
        )

    def _handle_contract_list_mobile(self, body):
        try:
            payload = json.loads(body.decode("utf-8"))
            filters = {}
            for item in payload.get('datas', []):
                key = item['id'].casefold()
                if key in filters:
                    raise ValueError
                filters[key] = item['val']
            htbh = filters.get('htbh', '')
            title = filters.get('title', '')
            customer = filters.get('ord')
            if 'datatype' in filters or 'ord' in filters:
                if filters.get('datatype') != 'tel' or type(customer) is not int or customer <= 0:
                    raise ValueError
            page_size = int(filters.get('pagesize', 20))
            page = int(filters.get('pageindex', 1))
            if min(page, page_size) < 1 or not all(isinstance(v, str) for v in (htbh, title)):
                raise ValueError
        except (ValueError, TypeError, KeyError, AttributeError):
            self._send_json(200, {"header": {"status": 1, "message": "invalid filters"}})
            return
        with self.state.lock:
            self.state.counters["contract_lookup"] += 1
            rows = []
            for contract in self.state.contracts.values():
                if customer is not None and contract['customer_id'] != customer:
                    continue
                subject = contract.get('details', {}).get('Title', '')
                if htbh not in contract['number'] or (title and title not in (subject or '')):
                    continue
                rows.append(
                    [
                        contract["ord"],
                        contract["number"],
                        contract["customer_name"], contract["ord"], contract["customer_name"],
                        subject, contract['number'],
                    ]
                )
        rows.sort(key=lambda row: row[0])
        start = max(0, page - 1) * page_size
        response = {
            "header": {"status": 0},
            "body": {
                "source": {
                    "type_": "table",
                    "table": {
                        "cols": [{'id': key} for key in ['Id', 'htbh', 'company', 'ord', 'CompanyName', 'title', 'htid']] if rows else [],
                        "rows": rows[start : start + page_size],
                        "page": {
                            "pageindex": page,
                            "pagesize": page_size,
                            "recordcount": len(rows),
                            "pagecount": (len(rows) + page_size - 1) // page_size,
                        },
                    },
                }
            },
        }
        self._send_json(200, response)

    def _handle_contract_detail_api(self, body):
        try:
            payload = json.loads(body.decode("utf-8"))
        except Exception:
            self._send_json(200, {"Code": 300, "Msg": "invalid json"})
            return
        try:
            ord_value = int(payload.get("ord"))
        except Exception:
            self._send_json(200, {"Code": 300, "Msg": "bad ord"})
            return
        with self.state.lock:
            self.state.counters["contract_detail"] += 1
            contract = self.state.contracts.get(ord_value)
            if contract is None:
                self._send_json(200, {"Code": 300, "Msg": "Mock contract not found"})
                return
            data = {
                "CompanyId": contract["customer_id"],
                "Htid": contract["number"],
                "HTId": contract["number"],
                "CompanyName": contract["customer_name"],
                "Remark": contract["remark"],
            }
            address = contract["address_rows"][0] if contract["address_rows"] else blank_contract_address()
            snapshot = {
                "receiver": address[1],
                "mobile": address[2],
                "phone": address[3],
                "AllAddress": address[4],
                "zip": address[5],
            }
            detail = contract.get('observation_fixture', {**contract.get('details', {}), 'ord': ord_value, **data, 'address': snapshot,
                'addresslist': [] if address == blank_contract_address() else [dict(
                    zip(CONTRACT_ADDRESS_COLUMNS, address), addressId=contract.get('address_row_id', address[0]))],
                **({'SpStatus': contract['approval'], 'CurSp': contract.get('approver', '')}
                   if not contract.get('omit_approval', False) else {}),
                'contract_version': contract.get('stable_contract_version', contract['savetimestamp']),
                'contractlist': contract.get('details', {}).get('contractlist', [])})
            envelope = {'Code': 200, 'Msg': 'OK', 'Data': detail, **contract.get('detail_status', {})}
        self._send_json(200, envelope)


class LoopbackServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def handle_error(self, request, client_address):
        # 超时/并发拒绝场景客户端会提前断开连接，属隔离假上游的预期行为，不打印堆栈。
        _, exc_value, _ = sys.exc_info()
        if isinstance(exc_value, (BrokenPipeError, ConnectionResetError)):
            return
        super().handle_error(request, client_address)


def pick_free_port():
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def wait_gateway(proc, base_url, log_path, timeout=15.0):
    deadline = time.time() + timeout
    last_error = None
    while time.time() < deadline:
        if proc.poll() is not None:
            with open(log_path, "r", encoding="utf-8", errors="replace") as fh:
                tail = fh.read()[-4000:]
            raise RuntimeError(
                "bridge 提前退出（code=%s）。请确认二进制用 `cargo build --features shipping-simulator` 构建。\n%s"
                % (proc.returncode, tail)
            )
        try:
            with urllib.request.urlopen(base_url + "/healthz", timeout=1.0) as resp:
                payload = json.loads(resp.read().decode("utf-8"))
            features = payload.get("features", {}).get("shipping_addresses", {})
            if (
                payload.get("ok") is True
                and features.get("simulator") is True
                and features.get("read_enabled") is True
                and features.get("write_enabled") is True
            ):
                return payload
            last_error = "healthz 能力不符：%s" % json.dumps(features, ensure_ascii=False)
        except Exception as exc:
            last_error = str(exc)
        time.sleep(0.05)
    with open(log_path, "r", encoding="utf-8", errors="replace") as fh:
        tail = fh.read()[-4000:]
    raise RuntimeError("bridge 启动超时：%s\n%s" % (last_error, tail))


class LoopbackRuntime:
    def __init__(self, bridge_bin, state_dir):
        self.bridge_bin = bridge_bin
        self.state_dir = state_dir
        self.state = LoopbackState()
        self.httpd = LoopbackServer(("127.0.0.1", 0), LoopbackHandler)
        self.httpd.loopback_state = self.state
        self.mock_thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.mock_thread.start()
        self.mock_url = "http://127.0.0.1:%s" % self.httpd.server_address[1]
        self.bridge_port = pick_free_port()
        self.bridge_url = "http://127.0.0.1:%s" % self.bridge_port
        self.log_path = os.path.join(state_dir, "bridge.log")
        self.log_file = open(self.log_path, "w", encoding="utf-8")
        env = {}
        for key, value in os.environ.items():
            if not key.startswith("ZB_") and not key.lower().endswith('_proxy'):
                env[key] = value
        env.update(
            {
                "ZB_BASE_URL": self.mock_url,
                "ZB_BIND": "127.0.0.1:%s" % self.bridge_port,
                "ZB_WEB_USER": "loopback-web",
                "ZB_WEB_PASSWORD": "loopback-web-password",
                "ZB_SAVE_USER": "loopback-save",
                "ZB_SAVE_PASSWORD": "loopback-save-password",
                "ZB_API_USER": "loopback-api",
                "ZB_API_PASSWORD": "loopback-api-password",
                "ZB_ACCESS_TOKEN": BRIDGE_TOKEN,
                "ZB_STATE_DIR": os.path.join(state_dir, "bridge-state"),
                "ZB_SCHEME_SYNC_SECONDS": "0",
                "ZB_SCHEME_SCAN_MAX_ID": "1",
                "ZB_FORWARD_CACHE_SECONDS": "0",
                "ZB_HTTP_TIMEOUT_SECONDS": "1",
                "ZB_SHIPPING_ADDRESSES_ENABLED": "1",
                "ZB_SHIPPING_OBSERVATION_ENABLED": "1",
                "ZB_DETAIL_SUBMISSIONS_ENABLED": "1",
                # Default loopback exercises the production-safe closed gate;
                # the simulator start path opts in explicitly below.
                "ZB_SHIPPING_ADDRESS_WRITE_ENABLED": "0",
                "ZB_SHIPPING_ADDRESS_MODIFY_ENABLED": "0",
                "RUST_LOG": "warn",
            }
        )
        self.env = env
        self.children = []
        self.proc, self.health = self.start_bridge(self.bridge_port)

    def start_bridge(self, port):
        bind = '127.0.0.1:%s' % port
        proc = subprocess.Popen(
            [self.bridge_bin, '--shipping-simulator'],
            env=dict(self.env, ZB_BIND=bind, ZB_SHIPPING_ADDRESS_WRITE_ENABLED='1'),
            stdout=self.log_file,
            stderr=subprocess.STDOUT,
        )
        self.children.append(proc)
        return proc, wait_gateway(proc, 'http://' + bind, self.log_path)

    def close(self):
        for proc in self.children:
            if proc.poll() is not None:
                continue
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        if getattr(self, "httpd", None) is not None:
            self.httpd.shutdown()
            self.httpd.server_close()
        if getattr(self, "log_file", None) is not None:
            try:
                self.log_file.close()
            except Exception:
                pass


class Client:
    def __init__(self, base_url):
        self.base_url = base_url
        self.versions = {}

    def request(self, method, path, payload=None, auth=True, timeout=10.0):
        data = None
        headers = {}
        if auth:
            headers["Authorization"] = "Bearer " + BRIDGE_TOKEN
        if payload is not None:
            data = json_bytes(payload)
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(
            self.base_url + path, data=data, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                if path.endswith('/shipping-observation') or '-submissions' in path:
                    assert resp.headers['Cache-Control'] == 'no-store'
                raw = resp.read()
                return resp.status, parse_response(raw)
        except urllib.error.HTTPError as exc:
            if path.endswith('/shipping-observation') or '-submissions' in path:
                assert exc.headers['Cache-Control'] == 'no-store'
            raw = exc.read()
            return exc.code, parse_response(raw)

    def get(self, path, auth=True):
        return self.request("GET", path, auth=auth)

    def post(self, path, payload, auth=True):
        return self.request("POST", path, payload=payload, auth=auth)

    def put(self, path, payload, auth=True):
        contract_id = int(path.split('/')[3])
        if 'expected_contract_version' not in payload:
            payload = dict(payload, expected_contract_version=self.versions.get(contract_id, 'unknown'))
        status, result = self.request('PUT', path, payload=payload, auth=auth)
        if status == 200:
            self.versions[contract_id] = result['contract_version']
        return status, result


def parse_response(raw):
    if not raw:
        return None
    text = raw.decode("utf-8", errors="replace")
    try:
        return json.loads(text)
    except Exception:
        return text


def assert_true(condition, message, detail=None):
    if condition:
        return
    if detail is not None:
        raise AssertionError("%s: %s" % (message, detail))
    raise AssertionError(message)


def assert_ok_status(status, body, expected_status, context):
    if status != expected_status:
        raise AssertionError("%s: HTTP %s != %s, body=%s" % (context, status, expected_status, body))
    if expected_status >= 400:
        assert_true(
            isinstance(body, dict) and body.get("ok") is False,
            "%s: 错误响应必须是 ok=false 信封" % context,
            body,
        )
        error = body.get("error", {})
        assert_true(isinstance(error.get("code"), str), "%s: 缺少 error.code" % context, body)
        return error
    assert_true(isinstance(body, dict) and body.get("ok") is True, "%s: 缺 ok=true" % context, body)
    return body


def expect_error(status, body, expected_status, expected_code, hint_contains=()):
    error = assert_ok_status(status, body, expected_status, expected_code)
    assert_true(
        error.get("code") == expected_code,
        "错误码不符：%s != %s" % (error.get("code"), expected_code),
        body,
    )
    hint = error.get("hint") or ""
    for needle in hint_contains:
        assert_true(needle in hint, "缺少提示 %s：%s" % (needle, hint), body)
    return error


def validate_binding(data, ord_key, number_key, expected_ord, number, customer_id, name):
    assert_true(type(data.get(ord_key)) is int and data[ord_key] == expected_ord
                and data.get(number_key) == number and data.get('HTId') == number
                and type(data.get('CompanyId')) is int and data['CompanyId'] == customer_id
                and data.get('CompanyName') == name, '创建回执或详情绑定失败')


def contract_page(client, key, value, index, extra=()):
    status, body = client.post(
        "/v1/mobile/salesmanage/contract/billlist.asp",
        {
            "session": "",
            "cmdkey": "refresh",
            "datas": [
                {"id": key, "val": value},
                {"id": "pagesize", "val": 50},
                {"id": "pageindex", "val": index},
                *extra,
            ],
        },
    )
    assert_true(status == 200, "查合同列表失败", body)
    assert_true(type(body['header']['status']) is int and body['header']['status'] == 0, '列表返回失败')
    return body['body']['source']['table']


def check_customer_filter(client, state):
    def query(customer, page=1, number='FILTER'):
        extra = [{'id': 'datatype', 'val': 'tel'}]
        if customer is not None:
            extra.append({'id': 'ord', 'val': customer})
        return contract_page(client, 'htbh', number, page, extra)

    fixtures = {}
    for ident in range(9100, 9152):
        number = 'FILTER' if ident in (9100, 9151) else 'FILTER-' + str(ident)
        fixtures[ident] = state._new_contract(ident, number, 8 if ident == 9100 else 7, '同名客户', '')
    with state.lock:
        assert_true(not fixtures.keys() & state.contracts.keys(), '客户过滤夹具冲突')
        state.contracts.update(fixtures)
    try:
        assert_true(contract_page(client, 'htbh', 'FILTER', 1)['page']['recordcount'] == 52, '普通查询异常')
        for customer, page, total, expected in [(7, 1, 51, list(range(9101, 9151))),
                                                 (7, 2, 51, [9151]), (8, 1, 1, [9100])]:
            table = query(customer, page)
            column = [col['id'] for col in table['cols']].index('ord')
            assert_true(table['page']['recordcount'] == total and
                        [row[column] for row in table['rows']] == expected, '按客户分页或合同键错误')
        empty = query(8, number='FILTER-9101')
        assert_true(empty['page']['recordcount'] == 0 and empty['cols'] == [] and empty['rows'] == [],
                    '同名异客未返回零列零行')
        for invalid in (None, 0, -1, True, '7', '07', '7x'):
            try:
                query(invalid)
            except AssertionError as exc:
                assert_true(str(exc) == '列表返回失败', '非法客户键错误响应')
            else:
                raise AssertionError('非法客户键被接受')
    finally:
        with state.lock:
            for ident in fixtures:
                del state.contracts[ident]


def exact_candidate(client, key, value):
    seen = set()
    matches = []
    total = None
    index = 1
    error = '合同列表不完整或不唯一'
    assert_true(isinstance(value, str) and value.strip(), error)
    while True:
        table = contract_page(client, key, value, index)
        page, rows = table['page'], table['rows']
        if total is None:
            total = page.get('recordcount')
            assert_true(type(total) is int and total > 0, error)
        pages = (total + 49) // 50
        expected = dict(pageindex=index, pagesize=50, recordcount=total)
        if 'pagecount' in page:
            expected['pagecount'] = pages
        assert_true(all(type(page.get(name)) is int and page[name] == count
                        for name, count in expected.items()) and isinstance(rows, list)
                    and len(rows) == min(50, total - len(seen)), error)
        columns = [col.get('id') for col in table['cols']]
        assert_true(all(isinstance(name, str) and name.strip() for name in columns)
                    and len(set(map(str.casefold, columns))) == len(columns), error)
        for cells in rows:
            assert_true(isinstance(cells, list) and len(cells) == len(columns), error)
            row = dict(zip(columns, cells))
            ident = row.get('Id')
            assert_true(type(ident) is int and ident > 0 and ident not in seen, error)
            seen.add(ident)
            assert_true(all(isinstance(row.get(name), str) and row[name].strip()
                            for name in ('htbh', 'company')) and 'title' in row
                        and (isinstance(row['title'], str) or row['title'] is None)
                        and isinstance(row[key], str) and value in row[key], error)
            assert_true(type(row.get('ord')) is int and row['ord'] == ident
                        and row.get('htid') == row['htbh'] and row.get('CompanyName') == row['company'],
                        '合同兼容列不一致')
            if row[key] == value:
                matches.append(row)
        if index == pages:
            break
        index += 1
    assert_true(len(matches) == 1, error)
    return matches[0]


def lookup_contract_by_number(client, number, customer_name):
    row = exact_candidate(client, 'htbh', number)
    title = '回环联调合同-' + number
    assert_true(row['company'] == customer_name and row['title'] == title
                and exact_candidate(client, 'title', title) == row, '合同列表绑定失败')
    return row['Id']


def create_and_receipt(client, state, number, customer_name="样例客户", customer_id=7):
    title = "回环联调合同-" + number
    status, body = client.post(
        "/v1/openapi/sale/contract/add",
        {
            "HTId": number,
            "Title": title,
            "CompanyName": customer_name,
            "CompanyId": customer_id,
            "DeliveryAddress": "原有送货地址",
            "DeliveryWay": "送货",
            "Remark": "保留的表头备注",
            "contractList": [{'ProductName': '模拟商品1', 'ProductCode': 'P001', 'Num': 3,
                              'sysIcusIInheritIdIidI4023': '模拟物流',
                              'productUnitName': '箱', 'Price': 90, 'Discount': 1,
                              'Concessions': 0, 'InvoiceTypeName': '模拟票据'}],
        },
    )
    assert_true(status == 200, "OpenAPI 创建合同失败", body)
    assert_true(body.get("Code") == 200, "OpenAPI 创建合同未成功", body)
    receipt = body.get('Data')
    assert_true(isinstance(receipt, dict) and type(receipt.get('Ord')) is int and receipt['Ord'] > 0,
                '无可信新增主键，停止后续请求')
    receipt_ord = lookup_contract_by_number(client, number, customer_name)
    validate_binding(body['Data'], 'Ord', 'HTID', receipt_ord, number, customer_id, customer_name)
    status, detail = client.post("/v1/openapi/sales/contract/detail", {"ord": receipt_ord})
    assert_true(status == 200, "读取合同详情失败", detail)
    assert_true(detail.get("Code") == 200, "详情未成功", detail)
    validate_binding(detail['Data'], 'ord', 'Htid', receipt_ord, number, customer_id, customer_name)
    assert_true(detail['Data'].get('Title') == title, '创建回执或详情绑定失败')
    client.versions[receipt_ord] = detail['Data']['contract_version']
    assert all(row['Id'] and row['sysIcusIInheritIdIidI4023'] == '模拟物流' for row in detail['Data']['contractlist'])
    return receipt_ord


def five_fields(snapshot):
    return {
        "recipient": snapshot.get("recipient"),
        "mobile": snapshot.get("mobile"),
        "phone": snapshot.get("phone"),
        "address": snapshot.get("address"),
        "postal_code": snapshot.get("postal_code"),
    }


def expected_five(recipient, mobile, phone, address, postal_code):
    return {
        "recipient": recipient,
        "mobile": mobile,
        "phone": phone,
        "address": address,
        "postal_code": postal_code,
    }


def set_payload(customer_id, address):
    return {
        "customer_id": customer_id,
        "address_id": address["address_id"],
        "expected_address_version": address["address_version"],
    }


def run_self_test(bridge_bin):
    steps = []

    def step(name):
        steps.append(name)
        print("[loopback] %s" % name, flush=True)

    import approval_evidence
    step('离线审批人员观测比对，未获实时提交凭证始终拒写')
    approval_evidence.self_test()
    from detail_submissions import exercise, upgrade
    from completion import exercise as check_completion
    from completion import string_line_fixture
    step('新增不预填五项，按详情字符串行键与原值补全')
    with tempfile.TemporaryDirectory(prefix='zb-string-lines-') as directory:
        runtime = LoopbackRuntime(bridge_bin, directory)
        try:
            string_line_fixture(runtime, Client)
        finally:
            runtime.close()
    step('一次补全、首次保存送审、版本漂移和断开重启')
    with tempfile.TemporaryDirectory(prefix='zb-completion-') as directory:
        runtime = LoopbackRuntime(bridge_bin, directory)
        try:
            check_completion(runtime, Client, capabilities, pick_free_port, json_bytes)
        finally:
            runtime.close()
    from split_gifts import exercise as check_split_gifts
    with tempfile.TemporaryDirectory(prefix='zb-detail-upgrade-') as directory:
        runtime = LoopbackRuntime(bridge_bin, directory)
        try:
            upgrade(runtime, Client, pick_free_port, json_bytes, bridge_bin)
        finally:
            runtime.close()
    step('明细单发、断开、双进程重启及损坏账本')
    with tempfile.TemporaryDirectory(prefix='zb-detail-') as directory:
        runtime = LoopbackRuntime(bridge_bin, directory)
        try:
            exercise(runtime, Client, capabilities, pick_free_port, json_bytes)
        finally:
            runtime.close()
    with tempfile.TemporaryDirectory(prefix="zb-shipping-loopback-") as state_dir:
        runtime = LoopbackRuntime(bridge_bin, state_dir)
        try:
            state = runtime.state
            client = Client(runtime.bridge_url)
            health = runtime.health
            features = health["features"]["shipping_addresses"]

            step("healthz 版本化契约与能力检测")
            assert_true(
                features.get("contract_version") == "shipping-addresses/v1",
                "contract_version 不符",
                features,
            )
            assert_true(features.get("simulator") is True, "未标记模拟器", features)
            assert_true(features.get("read_enabled") is True, "读取能力未开启", features)
            assert_true(features.get("write_enabled") is True, "写入能力未开启", features)

            step('鉴权能力协商与模拟回执')
            expect_error(*client.get('/v1/contracts/capabilities', auth=False), 401, 'unauthorized')
            capability = capabilities(runtime.bridge_url)
            assert capability['instance'] == capabilities(runtime.bridge_url)['instance']
            step('OpenAPI 对账只读对象行，待审批不放行，非地址变化独立核对')
            assert_true(features['observation_enabled'] and not features['trusted_creation_enabled']
                        and not features['approval_submission_enabled'], '不得宣称正式审批或创建绑定能力')
            obs_path = '/v1/contracts/48/shipping-observation'
            observe = {'expected_number': 'LOOPBACK-48'}
            assert client.request('POST', obs_path, observe, auth=False)[0] == 401
            before = dict(state.counters)
            expect_error(*client.post(obs_path, dict(observe, approver_id=7)), 400, 'bad_request')
            with state.lock:
                state.contracts[48]['observation_fixture'] = {
                    'Htid': 'LOOPBACK-48', 'SpStatus': '待审批', 'CurSp': '样例审核员', 'FkDays': '0', 'contract_version': 'fixture',
                    'contractlist': [{'sysIcusIInheritIdIidI4023': '模拟物流'}],
                    'addresslist': [{'addressId': '731', 'receiver': '示例', 'mobile': '001', 'phone': '002',
                                     'AllAddress': '样例路', 'zip': '000000', 'DeliveryRemark': '样例', 'Areaid': '33'}]}
            try:
                status, doc = client.post(obs_path, observe)
                assert_ok_status(status, doc, 200, '原生详情核对')
                assert_true(doc['shipping_address']['source_key'] == '731' and doc['approval_status'] == '待审批'
                            and not doc['ownership_verified'] and not doc['write_allowed'], '归属或审批误报')
                observe['expected_non_address_digest'] = doc['non_address_digest']
                expect_error(*client.post(obs_path, observe), 502, 'upstream_error')
                observe['expected_contract_version'] = 'fixture'
                failures = [{'SystemErrorSign': True, 'Msg': '无权限'}, {'Msg': '无权限'},
                            {'Msg': {}}, {'code': 400}, {'success': False}]
                for error in failures:
                    with state.lock:
                        state.contracts[48]['detail_status'] = error
                    for request in [{'expected_number': 'LOOPBACK-48'}, observe]:
                        expect_error(*client.post(obs_path, request), 502, 'upstream_error')
                with state.lock:
                    del state.contracts[48]['detail_status']
                    state.contracts[48]['observation_fixture']['FkDays'] = 0
                status, doc = client.post(obs_path, observe)
                assert_true(status == 200 and doc['non_address_matches'] is False, '漏报账期类型变化')
                expect_error(*client.post(obs_path, {'expected_number': 'OTHER'}), 502, 'upstream_error')
                assert_true(state.counters['contract_detail'] == before['contract_detail'] + 4 + 2 * len(failures) and
                            all(state.counters[k] == before[k] for k in before if k not in ('api_login','contract_detail')),
                            '只读核对访问了无关上游')
            finally:
                with state.lock:
                    del state.contracts[48]['observation_fixture']

            step('合成员工登录响应与失败语义')
            for user, password, success in [('review117', 'mock', True), ('review117', '', False), ('unknown', 'mock', False)]:
                payload = {'datas': [{'id': k, 'val': 'txt:' + v} for k, v in
                                     [('user', user), ('password', password), ('serialnum', '0123456789abcdef')]]}
                status, doc = client.post(API_LOGIN_PATH, payload)
                header = doc['header']
                assert_true(status == 200 and type(header['status']) is int and
                            header['status'] == (0 if success else 1) and
                            bool(header.get('session')) == success, '合成登录响应不符')
            step('合成客户和商品档案按客户过滤，单位价格隔离')
            status, page = client.get('/v1/raw?path=/SYSA/product/content.asp%3Ford%3D1')
            assert_true(status == 200 and '采购主单位' in page and '0.1 箱' in page, '单位明细缺失')
            status, logistics = client.get('/v1/logistics-companies')
            assert_true(status == 200 and logistics.get('enabled_count') == 1, '物流档案缺失', logistics)
            for cid, price in [(7, 90), (8, 100), (9, None)]:
                for path, key in [(CUSTOMERS, 'telord'), (PRODUCTS, 'company')]:
                    status, doc = client.post(path, {'cmdkey': 'refresh', 'datas': [{'id': key, 'val': str(cid)}]})
                    table = doc['body']['source']['table']
                    assert_true(status == 200 and len(table['rows']) == int(price is not None), '档案数量错误')
                    if price:
                        row = dict(zip([col['id'] for col in table['cols']], table['rows'][0]))
                        if path == CUSTOMERS:
                            assert_true(row['customer_id'] == cid and row['customer_name'] == CUSTOMER_NAMES[cid], '错客')
                        else:
                            assert_true(json.loads(row['archive_unit_prices']) == {'107': price, '106': price // 10}, '价格串客')
            step("客户多收货地址列表与客户隔离")
            status, body = client.get("/v1/customers/7/shipping-addresses")
            assert_ok_status(status, body, 200, "客户7地址列表")
            addresses = body["addresses"]
            assert_true(len(addresses) == 2, "客户7应有两个地址", addresses)
            by_recipient = {item["recipient"]: item for item in addresses}
            assert_true(set(by_recipient) == {"张三", "李四"}, "地址内容不符", addresses)
            addr1 = by_recipient["张三"]
            addr2 = by_recipient["李四"]
            assert_true(addr1["address_id"].startswith("sa_"), "地址标识格式", addr1)
            assert_true(addr1["address_version"].startswith("v1_"), "版本格式", addr1)
            assert_true(five_fields(addr1) == expected_five("张三", "13800000000", None, "示例路 1 号", "310000"), "五字段不符", addr1)
            status, body = client.get("/v1/customers/8/shipping-addresses")
            assert_ok_status(status, body, 200, "客户8地址列表")
            assert_true(len(body["addresses"]) == 1, "客户8应有一个地址", body)
            assert_true(body["addresses"][0]["recipient"] == "王五", "客户隔离不符", body)
            addr8 = body["addresses"][0]

            step("OpenAPI 创建 + 唯一条目回查/详情校验得到可信 ord")
            ord1 = create_and_receipt(client, state, "LOOP-PRIMARY")
            assert_true(ord1 == 49 and state.contracts[48]['number'] == 'LOOPBACK-48', '预置合同被覆盖')
            step('客户缺失或无效必须零创建、零设址')
            before = dict(state.counters)
            for value in [None, False, 0, -1, 99, '7', 7.0, {}, 8]:
                payload = {'HTId': 'INVALID', 'CompanyName': '样例客户'}
                payload['CompanyId'] = value
                status, result = client.post('/v1/openapi/sale/contract/add', payload)
                assert_true(status == 200 and result['Code'] == 300, '客户无效仍创建')
            assert_true(before == state.counters and len(state.contracts) == 2, '无效创建产生副作用')

            step('第二客户创建绑定及独立回读')
            ord8 = create_and_receipt(client, state, 'LOOP-SECOND', CUSTOMER_NAMES[8], 8)
            path8 = '/v1/contracts/%s/shipping-address' % ord8
            status, version = client.get(path8)
            assert_ok_status(status, version, 200, '客户8设址前版本读取')
            status, repeated_version = client.get(path8)
            assert_ok_status(status, repeated_version, 200, '客户8重复版本读取')
            assert_true(version['contract_version'] == repeated_version['contract_version'],
                        '重复读取合同版本不稳定')
            client.versions[ord8] = version['contract_version']
            status, result = client.put(path8, set_payload(8, addr8))
            assert_ok_status(status, result, 200, '客户8设址')
            status, result = client.get(path8)
            assert_ok_status(status, result, 200, '客户8回读')
            assert_true(result['customer_id'] == 8 and result['ord'] == ord8
                        and five_fields(result['shipping_address']) == five_fields(addr8)
                        and state.save_count_for(ord8) == 1 and state.save_count_for(ord1) == 0,
                        '客户8合同归属或五字段异常')
            status, report = client.post('/v1/contracts/%s/shipping-observation' % ord8,
                                         {'expected_number': 'LOOP-SECOND'})
            assert_ok_status(status, report, 200, '设址后原生详情核对')
            assert int(report['shipping_address']['source_key']) > 0
            assert five_fields(report['shipping_address']) == dict(five_fields(addr8), phone='')

            step('合成回执 Data=null 不得查号补造绑定或重建')
            class MissingReceipt:
                def __init__(self):
                    self.calls = []

                def post(self, path, payload):
                    self.calls.append(path)
                    return 200, {'Code': 200, 'Data': None}

            missing = MissingReceipt()
            try:
                create_and_receipt(missing, state, 'MISSING-RECEIPT')
            except AssertionError as exc:
                assert_true(str(exc) == '无可信新增主键，停止后续请求', '应拒绝空回执')
            else:
                raise AssertionError('空回执未拒绝')
            assert_true(missing.calls == ['/v1/openapi/sale/contract/add'], '丢回执后不得再请求')

            step('同名客户按数字键过滤、跨客同号、零列空页及过滤后分页')
            check_customer_filter(client, state)
            step('同品拆赠 1+1 和 2+1 新增五项逐行回读及歧义拒绝')
            check_split_gifts(client, CUSTOMER_NAMES[7])
            step('双模糊分页、部分匹配、跨号复制主题和跨页重复主键')
            number = 'PAGE-CHECK'
            title = '回环联调合同-' + number
            fixtures = {}
            for ident in range(9000, 9051):
                suffix = '' if ident == 9050 else '-' + str(ident)
                fixtures[ident] = dict(ord=ident, number=number + suffix, customer_name=CUSTOMER_NAMES[7],
                                       details={'Title': title + suffix})
            with state.lock:
                assert_true(not fixtures.keys() & state.contracts.keys(), '夹具冲突')
                state.contracts.update(fixtures)
            try:
                before_lookup = state.counters['contract_lookup']
                assert_true(lookup_contract_by_number(client, number, CUSTOMER_NAMES[7]) == 9050
                            and state.counters['contract_lookup'] == before_lookup + 4, '两组候选均应翻页')
                for field, replacement in [('number', number + '-only'), ('ord', 9049)]:
                    original = fixtures[9050][field]
                    fixtures[9050][field] = replacement
                    try:
                        lookup_contract_by_number(client, number, CUSTOMER_NAMES[7])
                    except AssertionError:
                        pass
                    else:
                        raise AssertionError('部分匹配或异常主键被接受')
                    fixtures[9050][field] = original
                fixtures[9000]['number'] = 'OTHER'
                fixtures[9000]['details']['Title'] = title
                try:
                    lookup_contract_by_number(client, number, CUSTOMER_NAMES[7])
                except AssertionError:
                    pass
                else:
                    raise AssertionError('跨号复制主题被接受')
            finally:
                with state.lock:
                    for ident in fixtures:
                        del state.contracts[ident]

            step('部分编号命中允许空主题，精确命中必须核实主题')
            matched = create_and_receipt(client, state, 'LOOPBACK')
            original_title = state.contracts[matched]['details']['Title']
            for empty in ('', None):
                state.contracts[matched]['details']['Title'] = empty
                try:
                    lookup_contract_by_number(client, 'LOOPBACK', CUSTOMER_NAMES[7])
                except AssertionError:
                    pass
                else:
                    raise AssertionError('精确命中空主题被接受')
            state.contracts[matched]['details']['Title'] = original_title

            step('不完整列表和矛盾详情禁止进入设址')
            class CorruptReceipt:
                def post(self, path, payload):
                    status, doc = client.post(path, payload)
                    if path.endswith('billlist.asp') and fault in ('missing', 'duplicate'):
                        table = doc['body']['source']['table']
                        table['cols'][0 if fault == 'missing' else -1] = {'id': 'other' if fault == 'missing' else 'ORD'}
                    if path.endswith('billlist.asp') and fault == 'float_alias':
                        table = doc['body']['source']['table']
                        col = [c['id'] for c in table['cols']].index('ord')
                        table['rows'][0][col] = float(table['rows'][0][col])
                    if path.endswith('billlist.asp') and fault == 'total':
                        doc['body']['source']['table']['page']['recordcount'] = 51
                    if path.endswith('billlist.asp') and fault == 'pagecount':
                        doc['body']['source']['table']['page']['pagecount'] = 2
                    if path.endswith('/detail') and fault == 'ord':
                        doc['Data']['ord'] = 48
                    if path.endswith('/detail') and fault == 'title':
                        doc['Data']['Title'] = 'OTHER'
                    return status, doc

            for fault in ('missing', 'duplicate'):
                try:
                    lookup_contract_by_number(CorruptReceipt(), 'LOOP-PRIMARY', CUSTOMER_NAMES[7])
                except AssertionError:
                    pass
                else:
                    raise AssertionError('缺失或重复列被接受')
            fault = 'float_alias'
            try:
                lookup_contract_by_number(CorruptReceipt(), 'LOOP-PRIMARY', CUSTOMER_NAMES[7])
            except AssertionError as exc:
                assert_true(str(exc) == '合同兼容列不一致', '拒绝原因错误', exc)
            else:
                raise AssertionError('兼容列 ord=49.0 不应匹配 Id=49')

            for fault in ['ord', 'title', 'total', 'pagecount']:
                reaches_detail = fault in ('ord', 'title')
                before = dict(state.counters)
                try:
                    create_and_receipt(CorruptReceipt(), state, 'BAD-' + fault)
                except AssertionError as exc:
                    assert_true(str(exc) == ('创建回执或详情绑定失败' if reaches_detail else '合同列表不完整或不唯一'), '拒绝原因错误', exc)
                else:
                    raise AssertionError('错误回执通过')
                for key, delta in [('contract_add', 1), ('contract_lookup', 1 + int(reaches_detail)),
                                   ('contract_detail', int(reaches_detail)), ('contract_save', 0)]:
                    assert_true(state.counters[key] == before[key] + delta, '异常回执出站次数错误', key)

            step("创建后留空地址：跳过设址且合同保持空白")
            before_save = state.counters["contract_save"]
            ord_blank = create_and_receipt(client, state, "LOOP-BLANK")
            status, body = client.get("/v1/contracts/%s/shipping-address" % ord_blank)
            assert_ok_status(status, body, 200, "空白合同回读")
            assert_true(body["shipping_address"] is None, "空白合同应为 null", body)
            assert_true(state.counters["contract_save"] == before_save, "留空不应触发保存", state.counters)
            assert_true(state.contracts[ord_blank]["address_rows"][0] == blank_contract_address(), "留空合同地址被改动", state.contracts[ord_blank])

            step('空址和写前均拒绝页面主键错单')
            blank_path = '/v1/contracts/%s/shipping-address' % ord_blank
            state.contracts[ord_blank]['ord'] = ord1
            try:
                assert_true(client.get(blank_path)[0] == 502, '空址错单未拒绝')
                assert_true(client.put(blank_path, set_payload(7, addr1))[0] == 502, '写前错单未拒绝')
                assert_true(state.counters['contract_save'] == before_save, '错单发生保存')
            finally:
                state.contracts[ord_blank]['ord'] = ord_blank

            step("首次设址成功 + 五字段回读 + 保留无关字段")
            path1 = "/v1/contracts/%s/shipping-address" % ord1
            status, version = client.get(path1)
            assert_ok_status(status, version, 200, "首次设址前版本读取")
            status, repeated_version = client.get(path1)
            assert_ok_status(status, repeated_version, 200, "首次设址重复版本读取")
            assert_true(version["contract_version"] == repeated_version["contract_version"],
                        "首次设址重复读取合同版本不稳定")
            client.versions[ord1] = version["contract_version"]
            status, body = client.put(path1, set_payload(7, addr1))
            reply = assert_ok_status(status, body, 200, "首次设址")
            desired = expected_five("张三", "13800000000", None, "示例路 1 号", "310000")
            assert_true(five_fields(reply["shipping_address"]) == desired, "设址响应五字段不符", reply)
            assert_true(state.save_count_for(ord1) == 1, "首次设址应只保存一次", state.save_counts)
            assert_true(not state.corrupted_header_fields, "保存改动了表头字段", state.corrupted_header_fields)
            assert_true(not state.corrupted_contractlist, "保存改动了合同明细", state.corrupted_contractlist)
            status, body = client.get("/v1/contracts/%s/shipping-address" % ord1)
            assert_ok_status(status, body, 200, "设址后独立回读")
            assert_true(five_fields(body["shipping_address"]) == desired, "独立回读五字段不符", body)
            assert_true(state.contracts[ord1]["remark"] == "保留的表头备注", "合同备注被覆盖", state.contracts[ord1])

            step("重复相同快照幂等：零提交")
            status, body = client.put("/v1/contracts/%s/shipping-address" % ord1, set_payload(7, addr1))
            assert_ok_status(status, body, 200, "幂等设址")
            assert_true(state.save_count_for(ord1) == 1, "幂等设址不得再次提交", state.save_counts)

            step("同 ID 来源字段变化 -> address_changed，未提交")
            with state.lock:
                state.addresses[7][0][1] = "张三改"
            status, body = client.put("/v1/contracts/%s/shipping-address" % ord1, set_payload(7, addr1))
            expect_error(status, body, 409, "address_changed", hint_contains=("未提交",))
            assert_true(state.save_count_for(ord1) == 1, "来源变化不得提交", state.save_counts)

            step("跨客户合同归属不符 -> customer_mismatch，未提交")
            before_save = state.counters["contract_save"]
            mismatch_path = "/v1/contracts/%s/shipping-address" % ord_blank
            status, mismatch_version = client.get(mismatch_path)
            assert_ok_status(status, mismatch_version, 200, "客户归属反例版本读取")
            client.versions[ord_blank] = mismatch_version["contract_version"]
            status, body = client.put(mismatch_path, set_payload(8, addr8))
            expect_error(status, body, 409, "customer_mismatch")
            assert_true(state.counters["contract_save"] == before_save, "客户不符不得提交", state.counters)

            desired2 = expected_five("李四", "13900000000", "010-0", "示例路 2 号", "100000")
            step("审批通过合同可直接修改，不再由审批状态阻断")
            ord_approved = create_and_receipt(client, state, "LOOP-APPROVED")
            with state.lock:
                state.contracts[ord_approved]["approval"] = "审批通过"
            approved_path = "/v1/contracts/%s/shipping-address" % ord_approved
            status, approved_version = client.get(approved_path)
            assert_ok_status(status, approved_version, 200, "审批通过合同版本读取")
            client.versions[ord_approved] = approved_version["contract_version"]
            status, body = client.put(approved_path, set_payload(7, addr2))
            reply = assert_ok_status(status, body, 200, "审批通过合同修改")
            assert_true(five_fields(reply["shipping_address"]) == desired2, "审批通过合同五字段不符", reply)
            assert_true(state.save_count_for(ord_approved) == 1, "审批通过合同应只提交一次", state.save_counts)

            step("详情和修改页省略审批字段时仍可直接修改")
            ord_no_approval_fields = create_and_receipt(client, state, "LOOP-NO-APPROVAL-FIELDS")
            with state.lock:
                state.contracts[ord_no_approval_fields]["omit_approval"] = True
            no_approval_path = "/v1/contracts/%s/shipping-address" % ord_no_approval_fields
            status, no_approval_version = client.get(no_approval_path)
            assert_ok_status(status, no_approval_version, 200, "无审批字段合同版本读取")
            client.versions[ord_no_approval_fields] = no_approval_version["contract_version"]
            status, body = client.put(
                no_approval_path,
                set_payload(7, addr2),
            )
            reply = assert_ok_status(status, body, 200, "无审批字段合同修改")
            assert_true(five_fields(reply["shipping_address"]) == desired2, "无审批字段合同五字段不符", reply)
            assert_true(state.save_count_for(ord_no_approval_fields) == 1, "无审批字段合同应只提交一次", state.save_counts)

            step("目标已有备注/人工信息 -> address_conflict，未提交")
            ord_manual = create_and_receipt(client, state, "LOOP-MANUAL")
            with state.lock:
                state.contracts[ord_manual]["address_rows"] = [
                    ["0", "李四", "13900000000", "010-0", "示例路 2 号", "100000", "人工备注", "0"]
                ]
            before_save = state.counters["contract_save"]
            manual_path = "/v1/contracts/%s/shipping-address" % ord_manual
            status, manual_version = client.get(manual_path)
            assert_ok_status(status, manual_version, 200, "人工备注合同版本读取")
            client.versions[ord_manual] = manual_version["contract_version"]
            status, body = client.put(manual_path, set_payload(7, addr2))
            expect_error(status, body, 409, "address_conflict")
            assert_true(state.counters["contract_save"] == before_save, "人工备注不得覆盖", state.counters)


            step("提交后拒绝/重复/不确定/回读不一致语义")
            class Sink(BaseHTTPRequestHandler):
                hits = 0

                def do_POST(self):
                    Sink.hits += 1
                    self.send_error(400)

            sink = LoopbackServer(('127.0.0.1', 0), Sink)
            threading.Thread(target=sink.serve_forever, daemon=True).start()
            try:
                state.redirect_target = 'http://127.0.0.1:%d' % sink.server_port
                target = create_and_receipt(client, state, 'LOOP-OTHER')
                target_path = '/v1/contracts/%s/shipping-address' % target
                status, target_version = client.get(target_path)
                assert_ok_status(status, target_version, 200, '不确定提交合同版本读取')
                client.versions[target] = target_version['contract_version']
                state.save_mode = 'redirect_other'
                status, body = client.put(target_path, set_payload(7, addr2))
                expect_error(status, body, 502, 'upstream_uncertain')
                assert_true(state.save_count_for(target) == 1 and Sink.hits == 0, '跨端口重发')
            finally:
                sink.shutdown()
                sink.server_close()
            for mode, expected_status, expected_code, needles in [
                ('redirect', 502, 'upstream_uncertain', ('对账',)),
                ("rejected", 409, "upstream_rejected", ("对账", "不能视为零提交")),
                ("duplicate", 409, "upstream_duplicate", ("对账",)),
                ("uncertain", 502, "upstream_uncertain", ("不要自动重发", "对账")),
                ("readback_mismatch", 502, "readback_mismatch", ("对账",)),
            ]:
                ord_case = create_and_receipt(client, state, "LOOP-" + mode.upper())
                case_path = "/v1/contracts/%s/shipping-address" % ord_case
                status, case_version = client.get(case_path)
                assert_ok_status(status, case_version, 200, mode + "合同版本读取")
                client.versions[ord_case] = case_version["contract_version"]
                with state.lock:
                    state.save_mode = mode
                status, body = client.put(
                    case_path,
                    set_payload(7, addr2),
                )
                expect_error(status, body, expected_status, expected_code, hint_contains=needles)
                assert_true(
                    state.save_count_for(ord_case) == 1,
                    "%s 必须只提交一次" % mode,
                    state.save_counts,
                )
                assert_true(
                    "13800000000" not in json.dumps(body, ensure_ascii=False),
                    "%s 响应泄漏原始手机号" % mode,
                    body,
                )

            step("提交后返回登录页：不重发写请求，仅回读并重新登录")
            ord_login = create_and_receipt(client, state, "LOOP-LOGIN-PAGE")
            login_path = "/v1/contracts/%s/shipping-address" % ord_login
            status, login_version = client.get(login_path)
            assert_ok_status(status, login_version, 200, "登录页合同版本读取")
            client.versions[ord_login] = login_version["contract_version"]
            before_login = state.counters["web_login"]
            with state.lock:
                state.save_mode = "login_apply"
            status, body = client.put(
                "/v1/contracts/%s/shipping-address" % ord_login, set_payload(7, addr2)
            )
            reply = assert_ok_status(status, body, 200, "登录页后回读确认")
            assert_true(five_fields(reply["shipping_address"]) == desired2, "登录页后回读五字段", reply)
            assert_true(state.save_count_for(ord_login) == 1, "登录页响应不得重发写请求", state.save_counts)
            assert_true(state.counters["web_login"] > before_login, "回读应重新登录而非复用失效会话", state.counters)

            step("提交超时：已生效仅回读确认；未生效 504 且禁止重发")
            ord_timeout_ok = create_and_receipt(client, state, "LOOP-TIMEOUT-OK")
            timeout_ok_path = "/v1/contracts/%s/shipping-address" % ord_timeout_ok
            status, timeout_ok_version = client.get(timeout_ok_path)
            assert_ok_status(status, timeout_ok_version, 200, "超时成功合同版本读取")
            client.versions[ord_timeout_ok] = timeout_ok_version["contract_version"]
            with state.lock:
                state.save_mode = "timeout_apply"
            status, body = client.put(
                "/v1/contracts/%s/shipping-address" % ord_timeout_ok, set_payload(7, addr2)
            )
            reply = assert_ok_status(status, body, 200, "超时后回读确认")
            assert_true(five_fields(reply["shipping_address"]) == desired2, "超时回读五字段", reply)
            assert_true(state.save_count_for(ord_timeout_ok) == 1, "超时后不得重发", state.save_counts)

            ord_timeout_fail = create_and_receipt(client, state, "LOOP-TIMEOUT-FAIL")
            timeout_fail_path = "/v1/contracts/%s/shipping-address" % ord_timeout_fail
            status, timeout_fail_version = client.get(timeout_fail_path)
            assert_ok_status(status, timeout_fail_version, 200, "超时失败合同版本读取")
            client.versions[ord_timeout_fail] = timeout_fail_version["contract_version"]
            with state.lock:
                state.save_mode = "timeout_no_apply"
            status, body = client.put(
                "/v1/contracts/%s/shipping-address" % ord_timeout_fail, set_payload(7, addr2)
            )
            expect_error(status, body, 504, "upstream_timeout", hint_contains=("禁止重复提交", "对账"))
            assert_true(state.save_count_for(ord_timeout_fail) == 1, "超时不得重发", state.save_counts)
            status, body = client.get("/v1/contracts/%s/shipping-address" % ord_timeout_fail)
            assert_ok_status(status, body, 200, "超时后对账回读")
            assert_true(body["shipping_address"] is None, "未生效合同应保持空白", body)

            step('未确认的保存跨请求阻止重写，空地址 GET 不能解锁')
            before = dict(state.counters)
            for address in (addr2, addr1):
                status, body = client.put(
                    '/v1/contracts/%s/shipping-address' % ord_timeout_fail, set_payload(7, address)
                )
                expect_error(status, body, 409, 'state_conflict', hint_contains=('对账',))
            assert_true(before == state.counters and state.save_count_for(ord_timeout_fail) == 1,
                        '待对账 PUT 不得产生出站请求')

            step('同目录重启后未生效保存仍阻止重发，缺提交版本不能恢复幂等')
            runtime.proc.kill()
            runtime.proc.wait(timeout=5)
            runtime.proc, runtime.health = runtime.start_bridge(runtime.bridge_port)
            path = '/v1/contracts/%s/shipping-address' % ord_timeout_fail
            before = dict(state.counters)
            status, body = client.get(path)
            assert_ok_status(status, body, 200, '重启后对账')
            assert_true(body['shipping_address'] is None and state.counters['contract_get'] == before['contract_get'] + 1
                        and state.counters['web_login'] == before['web_login'] + 1,
                        '重启后未应用的地址应为空，冷会话登录一次再读取详情')
            before = dict(state.counters)
            expect_error(*client.put(path, set_payload(7, addr2)), 409, 'state_conflict')
            assert_true(before == state.counters and state.save_count_for(ord_timeout_fail) == 1,
                        '重启后待对账 PUT 不得出站')
            with state.lock:
                contract = state.contracts[ord_timeout_fail]
                contract['address_rows'] = [list(state.contracts[ord_timeout_ok]['address_rows'][0])]
                original = contract['remark']
                contract['remark'] = '独立变化'
            status, body = client.get(path)
            assert_true(status == 200 and five_fields(body['shipping_address']) == desired2, '迟到五项')
            before = dict(state.counters)
            expect_error(*client.put(path, set_payload(7, addr2)), 409, 'state_conflict')
            assert_true(before == state.counters, '非地址差异不能解锁')
            with state.lock:
                contract['remark'] = original
            assert_ok_status(*client.get(path), 200, '完整回读')
            before = dict(state.counters)
            expect_error(*client.put(path, set_payload(7, addr2)), 409, 'state_conflict')
            assert before == state.counters and state.save_count_for(ord_timeout_fail) == 1

            step('同进程及同目录双进程同合同并发写均拒绝，零额外出站')
            peer_port = pick_free_port()
            runtime.start_bridge(peer_port)
            peer = Client('http://127.0.0.1:%s' % peer_port)
            ord_concurrent = create_and_receipt(client, state, "LOOP-CONCURRENT")
            concurrent_path = "/v1/contracts/%s/shipping-address" % ord_concurrent
            status, concurrent_version = client.get(concurrent_path)
            assert_ok_status(status, concurrent_version, 200, "并发合同版本读取")
            client.versions[ord_concurrent] = concurrent_version["contract_version"]
            with state.lock:
                state.save_mode = "slow_apply"
            first_result = {}

            def first_call():
                first_result["value"] = client.put(
                    "/v1/contracts/%s/shipping-address" % ord_concurrent,
                    set_payload(7, addr2),
                )

            worker = threading.Thread(target=first_call)
            worker.start()
            deadline = time.monotonic() + 4
            while not state.save_count_for(ord_concurrent) and time.monotonic() < deadline:
                time.sleep(0.005)
            before = dict(state.counters)
            for contender in (peer, client):
                status, body = contender.put(
                    '/v1/contracts/%s/shipping-address' % ord_concurrent, set_payload(7, addr2)
                )
                expect_error(status, body, 409, 'state_conflict')
                assert_true(before == state.counters, '并发被拒请求不可访问上游')
            state.release_slow_save.set()
            worker.join(timeout=5)
            assert_true(not worker.is_alive(), "首个并发请求未结束")
            status, body = first_result["value"]
            reply = assert_ok_status(status, body, 200, "并发首个请求")
            assert_true(five_fields(reply["shipping_address"]) == desired2, "并发首个五字段", reply)
            assert_true(
                state.save_count_for(ord_concurrent) == 1,
                "并发请求只能有一次提交",
                state.save_counts,
            )

            step('稳定业务字段变化后旧详情版本不可用于设址')
            target = create_and_receipt(client, state, 'LOOP-ABA')
            path = f'/v1/contracts/{target}/shipping-address'
            status, frozen_reply = client.get(path)
            assert_ok_status(status, frozen_reply, 200, 'ABA初始版本读取')
            frozen = frozen_reply['contract_version']
            with state.lock:
                contract = state.contracts[target]
                contract['intro2'] = '稳定字段变化'
            assert client.get(path)[1]['contract_version'] != frozen
            expect_error(*client.request(
                'PUT', path,
                dict(set_payload(7, addr2), expected_contract_version=frozen),
            ), 409, 'state_conflict')
            assert state.save_count_for(target) == 0

            step('最终保存锁内校验，提交后发生其他变更也不得认领')
            for mode, expected_status, code in [('race_revision', 409, 'state_conflict'),
                                       ('race_source', 409, 'address_changed'),
                                       ('race_after', 502, 'readback_mismatch')]:
                target = create_and_receipt(client, state, mode)
                path = f'/v1/contracts/{target}/shipping-address'
                with state.lock:
                    state.save_mode = mode
                status, mode_version = client.get(path)
                assert_ok_status(status, mode_version, 200, mode + '合同版本读取')
                client.versions[target] = mode_version['contract_version']
                expect_error(*client.put(path, set_payload(7, addr2)), expected_status, code)
                with state.lock:
                    state.addresses[7][1][1] = '李四'
                    assert state.save_count_for(target) == 1
                    assert ('address_row_id' in state.contracts[target]) == (mode == 'race_after')

            step('异版回读不能解锁，同目录重启后双进程均零新增出站')
            runtime.proc.kill()
            runtime.proc.wait(timeout=5)
            runtime.proc, runtime.health = runtime.start_bridge(runtime.bridge_port)
            for reader in (client, peer):
                assert_ok_status(*reader.get(path), 200, '异版回读')
            with state.lock:
                contract = state.contracts[target]
                contract['address_rows'] = [blank_contract_address()]
                revision = state.next_timestamp(contract)
            before = dict(state.counters)
            for writer in (client, peer):
                payload = dict(set_payload(7, addr2), expected_contract_version=revision)
                expect_error(*writer.request('PUT', path, payload), 409, 'state_conflict')
            assert before == state.counters and state.save_count_for(target) == 1

            step('复读时合同字段变化不得幂等成功')
            target = create_and_receipt(client, state, 'LOOP-SAME-CHANGED')
            path = f'/v1/contracts/{target}/shipping-address'
            status, stable_before = client.get(path)
            assert_ok_status(status, stable_before, 200, '同址换版前版本读取')
            with state.lock:
                state.contracts[target]['web_override'] = {'Intro2': '复读变化'}
            payload = dict(set_payload(7, addr2), expected_contract_version=stable_before['contract_version'])
            expect_error(*client.request('PUT', path, payload), 409, 'state_conflict')
            assert state.save_count_for(target) == 0

            step('同版详情、空址、提交及双读回')
            target = create_and_receipt(client, state, 'LOOP-SAME')
            path = f'/v1/contracts/{target}/shipping-address'
            initial = client.get(path)[1]
            frozen = initial['contract_version']
            with state.lock:
                state.contracts[target]['stable_contract_version'] = frozen
            client.versions[target] = frozen
            assert initial['contract_version'] == frozen and initial['shipping_address'] is None
            observation = f'/v1/contracts/{target}/shipping-observation'
            request = {'expected_number': 'LOOP-SAME'}
            request['expected_non_address_digest'] = client.post(observation, request)[1]['non_address_digest']
            saved = assert_ok_status(*client.put(path, set_payload(7, addr2)), 200, '条件保存')
            with state.lock:
                state.contracts[target]['stable_contract_version'] = saved['contract_version']
            request['expected_contract_version'] = saved['contract_version']
            report = client.post(observation, request)[1]
            stale = client.post(observation, dict(request, expected_contract_version='stale-version'))
            assert_true(stale[0] == 502 and stale[1]['error']['code'] == 'upstream_error', '错误详情版本应拒绝')
            assert report['non_address_matches'] and report['contract_version'] == saved['contract_version']
            detail = client.post('/v1/openapi/sales/contract/detail', {'ord': target})[1]['Data']
            assert saved['contract_version'] == detail['contract_version'] == client.get(path)[1]['contract_version']
            assert detail['SpStatus'] == '无需审批' and detail['CurSp'] == ''
            assert five_fields(saved['shipping_address']) == five_fields(addr2)
            assert state.save_count_for(target) == 1

            step("兼容校验：未知字段/前导零/非法地址标识")
            status, body = client.post(
                "/v1/contracts/%s/shipping-address" % ord1,
                {"customer_id": 7, "address_id": "bad", "expected_address_version": "v1_x"},
            )
            assert_true(status in (404, 405), "未定义方法应被拒绝", body)
            status, body = client.put(
                "/v1/contracts/0/shipping-address",
                {"customer_id": 7, "address_id": "sa_" + "A" * 43, "expected_address_version": "v1_" + "B" * 43},
            )
            assert_true(status == 422, "ord=0 应 422", body)
            status, body = client.put(
                "/v1/contracts/48/shipping-address",
                {
                    "customer_id": 7,
                    "address_id": "sa_" + "A" * 43,
                    "expected_address_version": "v1_" + "B" * 43,
                    "unexpected": True,
                },
            )
            assert_true(status == 400, "未知字段应 400 bad_request", body)

            print(
                "[loopback] OK：%d 个场景通过（mock lists=%d posts=%d contract_gets=%d saves=%d adds=%d lookups=%d）"
                % (
                    len(steps),
                    state.counters["list_get"],
                    state.counters["list_post"],
                    state.counters["contract_get"],
                    state.counters["contract_save"],
                    state.counters["contract_add"],
                    state.counters["contract_lookup"],
                ),
                flush=True,
            )
        except Exception:
            try:
                with open(runtime.log_path, "r", encoding="utf-8", errors="replace") as fh:
                    tail = fh.read()[-4000:]
                if tail.strip():
                    print("\n--- bridge log tail ---\n%s" % tail, file=sys.stderr)
            except Exception:
                pass
            raise
        finally:
            runtime.close()


def run_serve(bridge_bin, string_lines=False):
    state_dir = tempfile.mkdtemp(prefix="zb-shipping-loopback-serve-")
    runtime = LoopbackRuntime(bridge_bin, state_dir)
    runtime.state.string_line_fixture = string_lines
    manifest = {
        "bridge": runtime.bridge_url,
        "instance": capabilities(runtime.bridge_url)['instance'],
        "mock": runtime.mock_url,
        "token": BRIDGE_TOKEN,
        "state_dir": state_dir,
        "contract_version": runtime.health["features"]["shipping_addresses"]["contract_version"],
        "features": runtime.health["features"],
        "catalog": {"customers": CUSTOMER_NAMES, "product_id": 1, "logistics_company": "模拟物流",
                    "synthetic": True, "creation_requires_integer_company_id": False},
        "customers": {"7": ["张三", "李四"], "8": ["王五"]},
        "contracts": {"48": "LOOPBACK-48"},
    }
    print(json.dumps(manifest, ensure_ascii=False), flush=True)

    stop = threading.Event()

    def handle(_signum, _frame):
        stop.set()

    signal.signal(signal.SIGINT, handle)
    signal.signal(signal.SIGTERM, handle)
    try:
        while not stop.is_set():
            if runtime.proc.poll() is not None:
                raise RuntimeError("bridge 进程意外退出：code=%s" % runtime.proc.returncode)
            stop.wait(0.2)
    finally:
        runtime.close()


def main():
    parser = argparse.ArgumentParser(description="收货地址契约离线回环联调入口")
    parser.add_argument(
        "--bridge",
        default="target/debug/zhibang-bridge",
        help="带 shipping-simulator 特性的 zhibang-bridge 二进制路径",
    )
    parser.add_argument(
        "--serve",
        action="store_true",
        help="启动后打印 JSON manifest 并常驻，直到 SIGINT/SIGTERM",
    )
    parser.add_argument('--string-lines', action='store_true', help='常驻回环使用字符串行键和模拟上游五项默认值')
    args = parser.parse_args()
    class NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, *args):
            return None
    urllib.request.install_opener(urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect()))
    bridge_bin = os.path.abspath(args.bridge)
    if not os.path.isfile(bridge_bin) or not os.access(bridge_bin, os.X_OK):
        print(
            "找不到可执行 bridge：%s\n先执行：cargo build --features shipping-simulator"
            % bridge_bin,
            file=sys.stderr,
        )
        return 2
    try:
        if args.serve:
            run_serve(bridge_bin, args.string_lines)
        else:
            run_self_test(bridge_bin)
    except Exception as exc:
        print("[loopback] FAILED: %s" % exc, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

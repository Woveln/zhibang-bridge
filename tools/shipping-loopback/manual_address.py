"""Isolated simulator binary, manual address selection flow on loopback only."""
import json
import os
import signal
import sys
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlparse

from unittest.mock import patch

import loopback as lb

original_save = lb.LoopbackHandler._handle_contract_save


def manual_save(handler, body):
    """Simulator-protocol manual saves: five-field snapshot rows, replace allowed."""
    form = parse_qs(body.decode(), keep_blank_values=True)
    def field(name):
        return form.get(name, [''])[0]
    if field('__completion') == '1' or not field('__commit_version') or not field('__customer'):
        return original_save(handler, body)
    keys, rows = lb.parse_form_table(field('b_f_sv_addresslist'))
    if not rows or rows[0][0] not in ('', '0'):
        return original_save(handler, body)
    ident = int(parse_qs(urlparse(handler.path).query)['ord'][0])
    state = handler.state
    mode = None
    with state.lock:
        contract = state.contracts[ident]
        assert keys == lb.CONTRACT_ADDRESS_COLUMNS and len(rows) == 1
        assert field('__customer') == str(contract['customer_id'])
        assert field('__billsavetimestamp') == contract['savetimestamp']
        commit = field('__commit_version')
        assert commit and commit != contract['savetimestamp']
        # 表单五项必须来自所选来源地址；引用列保持当前行原值（模拟器协议）。
        source, = [row for row in state.addresses[contract['customer_id']]
                   if [value.strip() for value in row[1:6]] == rows[0][1:6]]
        values = [value.strip() for value in source[1:6]]
        canonical = dict(v=1, customer_id=contract['customer_id'], address_id=field('__address'),
                         is_default=None, recipient=values[0] or None, mobile=values[1] or None,
                         phone=values[2] or None, address=values[3] or None, postal_code=values[4] or None)
        version = 'v1_' + lb.opaque(json.dumps(canonical, sort_keys=True, ensure_ascii=False,
                                               separators=(',', ':')))
        assert version == field('__address_version')
        assert [value.strip() for value in source[1:6]] == rows[0][1:6]
        mode = state.save_mode
        state.save_mode = None
        state.counters['contract_save'] += 1
        state.save_counts[ident] = state.save_count_for(ident) + 1
        if mode != 'timeout_no_apply':
            contract['address_rows'] = [list(rows[0])]
            contract['savetimestamp'] = commit
    # 超时模式让网关 1 秒 HTTP 超时先生效；未应用即结果不明。
    if mode in ('timeout_no_apply', 'timeout_apply'):
        time.sleep(1.2)
    handler._send(200, '保存成功', 'text/plain; charset=utf-8')


class ManualRuntime(lb.LoopbackRuntime):
    """The manual entrance is simulator-only: formal manual writes stay closed."""

    def start_bridge(self, port):
        self.env.setdefault('ZB_SHIPPING_MANUAL_ENABLED', '1')
        return super().start_bridge(port)


def verify(runtime):
    client = lb.Client(runtime.bridge_url)
    state = runtime.state
    path = '/v1/contracts/48/shipping-address'
    def put(payload):
        return client.request('PUT', path + '/manual', payload)
    def read():
        status, data = client.get(path)
        assert status == 200, data
        return data
    def choose(current, address, replace=False):
        selection = lb.set_payload(7, address)
        selection['expected_contract_version'] = current['contract_version']
        return dict(expected_address_revision=current['address_revision'],
                    replace_existing=replace, selection=selection)
    assert client.get('/v1/contracts/capabilities')[1]['shipping']['manual_write']
    assert runtime.health['features']['shipping_addresses']['manual_write_enabled']
    first, second = client.get('/v1/customers/7/shipping-addresses')[1]['addresses']
    current = read()
    assert current['shipping_address'] is None
    request = choose(current, second)
    assert client.request('PUT', path + '/manual', request, auth=False)[0] == 401
    # 审批未通过时先拒绝手动改址，也不产生任何保存。
    for override in ({'SpStatus': '待审批'}, {'CurSp': '审批人员'}, {'CurSp': None},
                     {'SpStatus': '待审批', 'CurSp': None}):
        state.contracts[48]['web_override'] = override
        status, body = put(request)
        assert status == 409 and body['error']['code'] == 'state_conflict', body
        assert state.save_count_for(48) == 0
    del state.contracts[48]['web_override']
    status, result = put(request)
    assert status == 200 and result == read(), (status, result)
    assert result['shipping_address']['recipient'] == '李四'
    assert state.save_count_for(48) == 1
    print('manual_fill approval_conflicts=4 save=1')
    # 旧版本重放与未确认换址都被版本/地址修订阻断。
    assert put(request)[0] == 409
    assert put(choose(result, first))[0] == 409
    replace = choose(result, first, True)
    state.contracts[48]['address_rows'][0][1] = '人工修改'
    assert put(replace)[0] == 409 and state.save_count_for(48) == 1
    status, result = put(choose(read(), first, True))
    assert status == 200 and result == read(), (status, result)
    assert result['shipping_address']['recipient'] == '张三'
    assert state.save_count_for(48) == 2
    print('manual_replace stale=0 save=2')
    # 超时且未生效：结果不明，待对账记录阻断一切后续写入，重启后同样。
    update = dict(business_type='正常', rows=[dict(
        row_id=int(state.contracts[48]['contract_rows'][0][0]),
        fields={'sysIcusIInheritIdIidI4023': '模拟物流'})])
    state.save_mode = 'timeout_no_apply'
    status, reply = put(choose(result, second, True))
    assert status == 504, (status, reply)
    runtime.proc.terminate()
    runtime.proc.wait(timeout=5)
    runtime.proc, runtime.health = runtime.start_bridge(runtime.bridge_port)
    current = read()
    assert current['shipping_address']['recipient'] == '张三'
    assert put(choose(current, first, True))[0] == 409 and state.save_count_for(48) == 3
    before_counts = dict(state.counters)
    status, result = client.post('/v1/contracts/48/detail-fields', update)
    assert status == 409 and result['error']['code'] == 'state_conflict', result
    assert state.counters == before_counts
    print('pending manual replay=0 detail=409 upstream=0')
    # 关闭手动开关后入口关闭，读取与阻断保持。
    runtime.proc.terminate()
    runtime.proc.wait(timeout=5)
    runtime.env['ZB_SHIPPING_MANUAL_ENABLED'] = '0'
    runtime.proc, runtime.health = runtime.start_bridge(runtime.bridge_port)
    assert not runtime.health['features']['shipping_addresses']['manual_write_enabled']
    assert read()['shipping_address']['recipient'] == '张三'
    before_counts = dict(state.counters)
    status, result = client.post('/v1/contracts/48/detail-fields', update)
    assert status == 409 and result['error']['code'] == 'state_conflict', result
    assert state.counters == before_counts
    print('manual_disabled read=200 detail=409 upstream=0')


def main():
    with tempfile.TemporaryDirectory() as directory, \
            patch.object(lb.LoopbackHandler, '_handle_contract_save', manual_save):
        runtime = ManualRuntime(os.path.abspath(sys.argv[1]), directory)
        try:
            if '--serve' in sys.argv:
                stop = threading.Event()
                for sig in (signal.SIGINT, signal.SIGTERM):
                    signal.signal(sig, lambda *_: stop.set())
                caps = lb.Client(runtime.bridge_url).get('/v1/contracts/capabilities')[1]
                print(json.dumps(dict(bridge=runtime.bridge_url, token=lb.BRIDGE_TOKEN,
                                      instance=caps['instance'], features=runtime.health['features'],
                                      customers=lb.CUSTOMER_NAMES, contracts={'48': 'LOOPBACK-48'})), flush=True)
                stop.wait()
            else:
                verify(runtime)
        finally:
            runtime.close()


if __name__ == '__main__':
    main()

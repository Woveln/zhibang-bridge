"""Default binary, local synthetic three-column contract address form."""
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
from order_smoke import DefaultRuntime, exercise


class ManualRuntime(DefaultRuntime):
    def start_bridge(self, port):
        self.env['ZB_SHIPPING_MANUAL_ENABLED'] = '1'
        return super().start_bridge(port)


original_save = lb.LoopbackHandler._handle_contract_save
columns = ['addressId', 'receiver', 'Areaid']
# 真实浏览器形态（2026-12-18 实测）：正式提交的 receiver 单元格是空串
# （linkbox 隐藏 input fieldvalue），收件人显示名不进入表单，服务端按
# addressId 派生快照。

def save(handler, body):
    form = parse_qs(body.decode(), keep_blank_values=True)
    def field(name):
        return form[name][0]
    keys, rows = lb.parse_form_table(field('b_f_sv_addresslist'))
    if not rows or rows[0][0] in ('', '0'):
        return original_save(handler, body)
    ident = int(parse_qs(urlparse(handler.path).query)['ord'][0])
    state = handler.state
    with state.lock:
        contract = state.contracts[ident]
        assert keys == columns and '__commit_version' not in form
        assert field('__billsavetimestamp') == contract['savetimestamp']
        # 生产实测（Ord=132）：每次 Modify 读取都重新生成叶字段 TimeStamp；
        # 与真实浏览器一致，提交必须带第二次读取（当次页面）的最新令牌。
        assert field('b_f_sv_TimeStamp') == contract['modify_stamp']
        assert field('b_f_sv_remark') == contract['remark']
        assert lb.parse_form_table(field('b_f_sv_contractlist'))[1] == contract['contract_rows']
        source, = [row for row in state.addresses[contract['customer_id']]
                   if rows == [[row[0], '', row[-1]]]]
        state.counters['contract_save'] += 1
        state.save_counts[ident] = state.save_count_for(ident) + 1
        contract['address_rows'] = [list(source)]
        state.next_modify_tokens(contract)
        mode, state.save_mode = state.save_mode, None
    if mode == 'timeout_apply':
        time.sleep(1.5)
    else:
        handler._send(200, '保存成功', 'text/plain; charset=utf-8')


def verify(runtime, frozen):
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
    # Use the address chosen before creation for the order with positive freight.
    order = lb.lookup_contract_by_number(client, 'SMOKE-1', '样例客户')
    path = f'/v1/contracts/{order}/shipping-address'
    detail = '/v1/openapi/sales/contract/detail'
    before = client.post(detail, dict(ord=order))[1]['Data']
    update = dict(business_type='正常', rows=[dict(row_id=before['contractlist'][0]['Id'])])
    for override in ({'SpStatus': '待审批'}, {'CurSp': '审批人员'}, {'CurSp': None},
                     {'SpStatus': '待审批', 'CurSp': None}):
        state.contracts[order]['web_override'] = override
        for status, body in (client.post(f'/v1/contracts/{order}/detail-fields', update),
                             put(choose(read(), frozen))):
            assert status == 409 and body['error']['code'] == 'state_conflict', body
        assert state.save_count_for(order) == 1
    del state.contracts[order]['web_override']
    print('approval conflicts detail=4 address=4 extra_saves=0')
    status, reply = put(choose(read(), frozen))
    assert status == 200 and reply == read(), (status, reply)
    after = client.post(detail, dict(ord=order))[1]['Data']
    assert after['contractlist'] == before['contractlist'] and after['Money1'] == '24.70'
    assert after['addresslist'][0]['addressId'] == '102' and state.save_count_for(order) == 2
    print('SMOKE-1 add=1 detail=1 address=1 lines_preserved')
    path = '/v1/contracts/48/shipping-address'
    current = read()
    assert current['shipping_address'] is None
    request = choose(current, second)
    assert client.request('PUT', path + '/manual', request, auth=False)[0] == 401
    # 每读必变的动态令牌（根 savetimestamp 与叶字段 TimeStamp）不是业务变化，
    # 但真实业务字段变化仍是冲突：两次写前复读之间 remark 变化（第一次读不变、
    # 第二次读变化）必须 409 零提交（reconcile_form_snapshot 表单对账拦下）。
    original_remark = state.contracts[48]['remark']
    state.contracts[48]['change_remark_after_read'] = 2
    status, body = put(request)
    assert status == 409 and body['error']['code'] == 'state_conflict', body
    assert state.save_count_for(48) == 0
    state.contracts[48]['remark'] = original_remark
    status, result = put(request)
    assert status == 200 and result == read(), (status, result)
    assert result['shipping_address']['recipient'] == '李四'
    assert put(request)[0] == 409
    assert put(choose(result, first))[0] == 409
    replace = choose(result, first, True)
    state.contracts[48]['address_rows'][0][1] = '人工修改'
    assert put(replace)[0] == 409 and state.save_count_for(48) == 1
    status, result = put(choose(read(), first, True))
    assert status == 200 and result == read(), (status, result)
    assert result['shipping_address']['recipient'] == '张三'
    assert state.save_count_for(48) == 2
    state.save_mode = 'timeout_apply'
    status, reply = put(choose(result, second, True))
    assert status == 504, (status, reply)
    runtime.proc.terminate()
    runtime.proc.wait(timeout=5)
    runtime.proc, runtime.health = runtime.start_bridge(runtime.bridge_port)
    current = read()
    assert current['shipping_address']['recipient'] == '李四'
    # 只读 GET 命中目标地址核销待核：重试同一目标（第二地址）应幂等 200 且零提交。
    assert put(choose(current, second, True))[0] == 200 and state.save_count_for(48) == 3
    # 待核已核销：不同目标（第一地址）的正常改址不再是 busy 409，允许新写入。
    status, result = put(choose(current, first, True))
    assert status == 200 and result == read(), (status, result)
    assert state.save_count_for(48) == 4
    print('fill=1 replace=1 stale=0 timeout_apply=1 restart_replay=0 reconcile_then_new_write=1')

    path = f'/v1/contracts/{order}/shipping-address'
    state.save_mode = 'timeout_apply'
    current = read()
    assert put(choose(current, first, True))[0] == 504
    update = dict(business_type='正常', rows=[dict(row_id=after['contractlist'][0]['Id'],
                  fields={'sysIcusIInheritIdIidI4090': '3.00'})])
    # 待核未核销（结果不明且尚未读取合同地址）时，明细写入被共享合同锁阻断，零上游出站。
    before_counts = dict(state.counters)
    status, result = client.post(f'/v1/contracts/{order}/detail-fields', update)
    assert status == 409 and result['error']['code'] == 'state_conflict', result
    assert state.counters == before_counts
    # 待核跨重启保留：重启并关闭手动改址后仍先被阻断，零上游出站。
    runtime.proc.terminate()
    runtime.proc.wait(timeout=5)
    runtime.env['ZB_SHIPPING_MANUAL_ENABLED'] = '0'
    runtime.proc, runtime.health = DefaultRuntime.start_bridge(runtime, runtime.bridge_port)
    assert not runtime.health['features']['shipping_addresses']['manual_write_enabled']
    before_counts = dict(state.counters)
    status, result = client.post(f'/v1/contracts/{order}/detail-fields', update)
    assert status == 409 and result['error']['code'] == 'state_conflict', result
    assert state.counters == before_counts
    # 只读 GET 命中目标地址后核销待核：地址读取恢复正常，不再阻断后续写入。
    assert read()['shipping_address']['recipient'] == '张三'
    print('pending_address detail_before_read=409 detail_after_restart=409 upstream=0 read_reconcile=1')


def main():
    headers = [dict(h, cansave=h['dbname'] in columns) for h in lb.CONTRACT_ADDRESS_HEADERS]
    source = lb.ADDRESS_HEADERS + [dict(dbname='areaId', title='地区')]
    with tempfile.TemporaryDirectory() as directory, patch.object(lb, 'ADDRESS_HEADERS', source), \
            patch.object(lb, 'CONTRACT_ADDRESS_HEADERS', headers), \
            patch.object(lb.LoopbackHandler, '_handle_contract_save', save):
        runtime = ManualRuntime(os.path.abspath(sys.argv[1]), directory)
        try:
            # 生产实测（Ord=132，2026-12-19 只读诊断）：Modify 页每次读取都重新
            # 生成根 savetimestamp 与叶字段 TimeStamp；开启后本回环与真实 ERP
            # 一样每读换令牌，验证正式改址容忍令牌变化且提交最新值。
            runtime.state.volatile_modify_tokens = True
            for addresses in runtime.state.addresses.values():
                for row in addresses:
                    row.append('88')
            if '--serve' in sys.argv:
                runtime.state.omit_freight_unit = '--omit-4090' in sys.argv
                stop = threading.Event()
                for sig in (signal.SIGINT, signal.SIGTERM):
                    signal.signal(sig, lambda *_: stop.set())
                caps = lb.Client(runtime.bridge_url).get('/v1/contracts/capabilities')[1]
                print(json.dumps(dict(bridge=runtime.bridge_url, token=lb.BRIDGE_TOKEN,
                                      instance=caps['instance'], features=runtime.health['features'],
                                      customers=lb.CUSTOMER_NAMES, contracts={'48': 'LOOPBACK-48'})), flush=True)
                stop.wait()
            else:
                frozen = lb.Client(runtime.bridge_url).get('/v1/customers/7/shipping-addresses')[1]['addresses'][1]
                exercise(runtime)
                verify(runtime, frozen)
        finally:
            runtime.close()


if __name__ == '__main__':
    main()

"""Exercise the default Bridge binary against synthetic loopback records only."""
import json
import os
import subprocess
import sys
import tempfile
import time
import urllib.error
from decimal import Decimal

from unittest.mock import patch

import loopback as lb
from create_evidence import evaluate


class DefaultRuntime(lb.LoopbackRuntime):
    def start_bridge(self, port):
        proc = subprocess.Popen([self.bridge_bin], stdout=self.log_file, stderr=subprocess.STDOUT,
                                env=dict(self.env, ZB_SHIPPING_CONTRACT_ENABLED='1'))
        self.children.append(proc)
        client = lb.Client(self.bridge_url)
        for _ in range(100):
            try:
                status, health = client.get('/healthz')
                assert status == 200 and health['ok']
                return proc, health
            except urllib.error.URLError:
                if proc.poll() is not None:
                    break
                time.sleep(0.05)
        self.close()
        raise RuntimeError('Gateway startup failed')


def exercise(runtime):
    client = lb.Client(runtime.bridge_url)
    state = runtime.state
    flags = runtime.health['features']['shipping_addresses']
    assert flags['read_enabled'] and flags['contract_read_enabled']
    assert not flags['simulator'] and not flags['write_enabled']
    status, caps = client.get('/v1/contracts/capabilities')
    assert status == 200
    assert caps['create']['mode'] == caps['shipping']['write_guard'] == 'none'
    status, addresses = client.get('/v1/customers/7/shipping-addresses')
    assert status == 200 and len(addresses['addresses']) == 2
    for index, freight in enumerate(['0', '2.50']):
        number = 'SMOKE-' + str(index)
        prefix = 'sysIcusIInheritIdIidI'
        item = dict(ProductName='模拟商品1', ProductCode='P001', Num=2.00, Price=12.35,
                    Discount=1, Concessions=0, InvoiceTypeName='模拟票据', productUnitName='件')
        for suffix in ('4089', '4090', '4092'):
            item[prefix + suffix] = ''
        payload = dict(HTId=number, Title='回环联调合同-' + number, CompanyName='样例客户',
                       contractList=json.dumps([item], ensure_ascii=False))
        payload['CompanyId'] = 7
        if index == 1:
            for invalid in (dict(CompanyName='样例'), dict(CompanyId=None), dict(CompanyId=8)):
                status, error = client.post('/v1/openapi/sale/contract/add', {**payload, **invalid})
                assert status == 200 and error['Code'] == 300
            with patch.dict(lb.CUSTOMER_NAMES, {8: '样例客户'}):
                without_id = {k: v for k, v in payload.items() if k != 'CompanyId'}
                status, error = client.post('/v1/openapi/sale/contract/add', without_id)
                assert status == 200 and error['Code'] == 300
            assert state.counters['contract_add'] == index and len(state.contracts) == index + 1
            print('partial/null/mismatch/ambiguous rejected=4 created=0')
        status, receipt = client.post('/v1/openapi/sale/contract/add', payload)
        assert status == 200 and receipt['Code'] == 200, receipt
        order = lb.lookup_contract_by_number(client, number, '样例客户')
        lb.validate_binding(receipt['Data'], 'Ord', 'HTID', order, number, 7, '样例客户')
        path = f'/v1/contracts/{order}/shipping-address'
        status, current = client.get(path)
        assert status == 200 and current['shipping_address'] is None, current
        assert current['customer_id'] == 7 and current['ord'] == order
        selection = lb.set_payload(7, addresses['addresses'][1])
        selection['expected_contract_version'] = current['contract_version']
        before = dict(state.counters)
        status, rejected = client.request('PUT', path, selection)
        assert status == 500 and rejected['error']['code'] == 'config_error'
        assert before == state.counters
        detail = '/v1/openapi/sales/contract/detail'
        status, initial = client.post(detail, dict(ord=order))
        assert status == 200 and initial['Code'] == 200
        row_id = initial['Data']['contractlist'][0]['Id']
        fields = {prefix + suffix: value for suffix, value in [
            ('4023', '模拟物流'), ('4089', '政策A'), ('4090', freight),
            ('4091', str(Decimal(freight) * 2)), ('4092', '0'), ('4093', '0')]}
        status, reply = client.post(f'/v1/contracts/{order}/detail-fields',
                                    dict(business_type='正常', rows=[dict(row_id=row_id, fields=fields)]))
        assert status == 200 and reply['ok'], reply
        status, result = client.post(detail, dict(ord=order))
        assert status == 200 and result['Code'] == 200
        data = result['Data']
        lb.validate_binding(data, 'ord', 'Htid', order, number, 7, '样例客户')
        line, = data['contractlist']
        assert line['Id'] == row_id and line['Unit'] == 106 and line['UnitName'] == '件'
        assert Decimal(str(line['num1'])) == Decimal('2.00') and line['priceAfterTax'] == '12.35' and data['Money1'] == '24.70'
        assert data['SpStatus'] == '无需审批' and not data['CurSp'] and data['addresslist'] == []
        fields[prefix + '4102'] = '正常'
        for key, expected in fields.items():
            assert line[key] == expected, (key, line[key], expected)
        assert client.get(path)[1]['shipping_address'] is None
        assert state.counters['contract_add'] == index + 1
        assert state.save_count_for(order) == state.detail_applied[order] == 1
        print(number, 'add=1 save=1 applied=1 amount=24.70 freight=', fields[prefix + '4091'])


def missing_receipt(runtime):
    """A stored order can lack a direct receipt. Only the test caller stops here."""
    client = lb.Client(runtime.bridge_url)
    state = runtime.state
    number = 'SMOKE-NULL'
    lines = [dict(ProductName='模拟商品1', ProductCode='P001', Num=1, Price=10,
                  Discount=1, Concessions=0, InvoiceTypeName='模拟票据',
                  productUnitName='件', Intro=label) for label in ('A', 'B')]
    payload = dict(HTId=number, Title='回环联调合同-' + number, CompanyName='样例客户',
                   contractList=json.dumps(lines))
    before = dict(state.counters)
    status, body = client.post('/v1/openapi/sale/contract/add', payload)
    assert status == 200 and body == dict(Code=200, Msg='成功', Data=None)
    event = dict(channel='openapi_add', source='final_response', redirected=False,
                 submissions=1, status=status, number=number, customer_id=7, body=body)
    assert evaluate(json.dumps(event)) == dict(reason='missing_direct_ord', ownership_verified=False,
                                              write_allowed=False, retry_allowed=False)
    candidate = lb.exact_candidate(client, 'htbh', number)['ord']
    for cid in (7, 8):
        filters = [dict(id='datatype', val='tel'), dict(id='ord', val=cid)]
        table = lb.contract_page(client, 'htbh', number, 1, filters)
        if cid == 8:
            assert table['page']['recordcount'] == 0 and not table['rows']
            continue
        assert table['page']['recordcount'] == 1
        row, = table['rows']
        fields = dict(zip([column['id'] for column in table['cols']], row))
        assert fields['ord'] == candidate and fields['htid'] == number
    with state.lock:
        first, second = state.contracts[candidate]['details']['contractlist']
        original = {row['Intro']: row['Id'] for row in (first, second)}
        first['Intro'], second['Intro'] = second['Intro'], first['Intro']
    status, detail = client.post('/v1/openapi/sales/contract/detail', dict(ord=candidate))
    assert status == 200 and detail['Code'] == 200
    lb.validate_binding(detail['Data'], 'ord', 'Htid', candidate, number, 7, '样例客户')
    rows = detail['Data']['contractlist']
    assert len(rows) == 2 and original['A'] != original['B']
    assert {row['Intro']: row['Id'] for row in rows} == {'A': original['B'], 'B': original['A']}
    for key, delta in [('contract_add', 1), ('contract_lookup', 3), ('contract_detail', 1), ('contract_save', 0)]:
        assert state.counters[key] == before[key] + delta, key
    print(number, 'add=1 lookup=3 detail=1 save=0 missing_direct_ord swapped_notes')


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as directory:
        instance = DefaultRuntime(os.path.abspath(sys.argv[1]), directory)
        try:
            exercise(instance)
            missing_receipt(instance)
        finally:
            instance.close()

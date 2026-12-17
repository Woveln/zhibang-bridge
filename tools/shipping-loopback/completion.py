import uuid
import hashlib
import json


def drift_cases(runtime, client_class):
    state = runtime.state
    client = client_class(runtime.bridge_url)
    logistics = 'sysIcusIInheritIdIidI4023'
    results = []
    for index, fault in enumerate(('SpStatus', 'remark', 'Price', 'CurSp', 'Intro', 'space')):
        number = 'DRIFT-' + str(index)
        line = dict(ProductName='模拟商品1', ProductCode='P001', Num=1, productUnitName='箱',
                    Price=90, Discount=1, Concessions=0, InvoiceTypeName='模拟票据',
                    Intro='原样 ', **{logistics: '原物流'})
        status, receipt = client.post('/v1/openapi/sale/contract/add', dict(
            HTId=number, Title=number, CompanyId=7, CompanyName='样例客户', Remark='备注 ', contractList=[line, line]))
        assert status == 200 and receipt['Code'] == 200
        ident = receipt['Data']['Ord']
        base = f'/v1/contracts/{ident}'
        status, report = client.post(base + '/shipping-observation', dict(expected_number=number))
        assert status == 200
        contract = state.contracts[ident]
        if fault in ('Price', 'Intro'):
            contract['contract_rows'][int(fault == 'Price')][contract['columns'].index(fault)] = '91' if fault == 'Price' else '原样'
        else:
            key = 'SpStatus' if fault == 'space' else fault
            contract['web_override'] = {key: {'SpStatus': '未审核', 'remark': '备注', 'CurSp': '模拟审批人', 'space': '无需审批 '}[fault]}
        row_id = int(contract['details']['contractlist'][0]['Id'])
        body = dict(request_id=str(uuid.uuid4()), customer_id=7, expected_number=number,
                    expected_contract_version=report['contract_version'], expected_non_address_digest=report['non_address_digest'],
                    rows=[dict(row_id=row_id, fields={logistics: '新物流'}, expected_fields={logistics: '原物流'})])
        status, _ = client.post(base + '/completion-submissions', body)
        results.append((fault, status, state.save_count_for(ident), state.detail_applied.get(ident, 0)))
    print('[drift] 状态、发送、落库', results)
    assert all(result[1:] == (409, 0, 0) for result in results)


def system_zero_ids(receipt, detail):
    freight = 'sysIcusIInheritIdIidI4091'
    if not isinstance(receipt, dict) or not isinstance(detail, dict):
        return set()
    for key, counterpart in [('Ord', 'ord'), ('CompanyId', 'CompanyId')]:
        if (type(receipt.get(key)) is not int or receipt[key] <= 0
                or type(detail.get(counterpart)) is not int or receipt[key] != detail[counterpart]):
            return set()
    for key, counterpart in [('HTId', 'Htid'), ('HTID', 'Htid'), ('CompanyName', 'CompanyName'),
                             ('contract_version', 'contract_version')]:
        if not isinstance(receipt.get(key), str) or not receipt[key].strip() or receipt[key] != detail.get(counterpart):
            return set()
    if detail.get('HTId', detail['Htid']) != detail['Htid']:
        return set()
    evidence, lines = receipt.get('initial_freight'), detail.get('contractlist')
    if not isinstance(evidence, list) or not isinstance(lines, list) or not lines or len(evidence) != len(lines):
        return set()
    values = {}
    result = set()
    for row in evidence:
        if not isinstance(row, dict) or set(row) != {'Id', 'source', 'value'}:
            return set()
        key = row['Id']
        if (not isinstance(key, str) or not key.isascii() or not key.isdecimal() or key.startswith('0')
                or key in values or row['source'] not in ('system', 'explicit', 'unknown')
                or not isinstance(row['value'], str)):
            return set()
        values[key] = row['value']
        if row['source'] == 'system' and row['value'] == '0':
            result.add(key)
    for row in lines:
        if (not isinstance(row, dict) or not isinstance(row.get('Id'), str) or row['Id'] not in values
                or values.pop(row['Id']) != row.get(freight)
                or any(key != 'Id' and key.strip().casefold() == 'id' for key in row)):
            return set()
    return result


def freight_fixture(client, state, line):
    freight = 'sysIcusIInheritIdIidI4091'
    path = '/v1/openapi/sale/contract/add'
    payload = dict(HTId='MIXED', Title='混合来源', CompanyId=7, CompanyName='样例客户')
    before = state.counters['contract_add']
    for invalid in [dict(line, initial_freight=[]), dict(line, source='system'), dict(line, **{freight: 0}),
                    dict(line, **{freight.lower(): '0'}), dict(line, **{freight: None})]:
        assert client.post(path, dict(payload, contractList=[invalid]))[1]['Code'] == 300
    duplicate = json.dumps(line)[:-1] + f',"{freight}":"2","{freight}":"0"}}'
    assert client.post(path, dict(payload, contractList='[' + duplicate + ']'))[1]['Code'] == 300
    assert client.post(path, dict(payload, contractList=json.dumps([dict(line, **{freight: 0.0})])))[1]['Code'] == 300
    assert state.counters['contract_add'] == before
    items = [dict(line, Id='9999'), dict(line, **{freight: '0'}), dict(line, **{freight: '1.20'})]
    status, doc = client.post(path, dict(payload, contractList=json.dumps(items)))
    assert status == 200 and doc['Code'] == 200
    receipt = doc['Data']
    detail = client.post('/v1/openapi/sales/contract/detail', dict(ord=receipt['Ord']))[1]['Data']
    first, second, third = receipt['initial_freight']
    assert first['Id'] != '9999' and second['source'] == third['source'] == 'explicit'
    assert second['value'] == '0' and third['value'] == '1.20'
    assert system_zero_ids(receipt, detail) == {first['Id']}
    for change in [dict(Ord=1), dict(CompanyId=8), dict(HTId='other'), dict(HTID='other'),
                   dict(contract_version='other'), dict(initial_freight=None)]:
        assert not system_zero_ids(dict(receipt, **change), detail)
    for invalid in [dict(first, Id='0' + first['Id']), dict(first, source='unknown'),
                    dict(first, source='explicit'), dict(first, value=0), dict(first, value='1')]:
        assert not system_zero_ids(dict(receipt, initial_freight=[invalid, second, third]), detail)
    for invalid in [[first, second], [first, second, second], [first, second, third, third]]:
        assert not system_zero_ids(dict(receipt, initial_freight=invalid), detail)
    print('[freight] 系统零、显式零及非零逐行区分，伪造和重复键零新增')


def string_line_fixture(runtime, client_class):
    client = client_class(runtime.bridge_url)
    state = runtime.state
    state.string_line_fixture = True
    line = dict(ProductName='模拟商品1', ProductCode='P001', Num=1, productUnitName='箱',
                Price=90, Discount=1, Concessions=0, InvoiceTypeName='模拟票据')
    status, receipt = client.post('/v1/openapi/sale/contract/add', dict(
        HTId='STRING-LINE', Title='同型夹具', CompanyId=7, CompanyName='样例客户', contractList=[line, line]))
    assert status == 200 and receipt['Code'] == 200
    ident = receipt['Data']['Ord']
    base = f'/v1/contracts/{ident}'
    path = base + '/completion-submissions'
    detail_path = '/v1/openapi/sales/contract/detail'
    status, detail = client.post(detail_path, dict(ord=ident))
    assert status == 200 and detail['Code'] == 200
    assert system_zero_ids(receipt['Data'], detail['Data']) == {row['Id'] for row in detail['Data']['contractlist']}
    keys = ['sysIcusIInheritIdIidI' + suffix for suffix in ('4102', '4023', '4089', '4090', '4091')]
    fields = dict(zip(keys[1:], ['模拟物流', '合成政策', '1', '1']))
    rows = []
    for item in detail['Data']['contractlist']:
        assert isinstance(item['Id'], str) and str(int(item['Id'])) == item['Id']
        old = {key: item[key] for key in keys}
        assert list(old.values()) == ['正常', '模拟原物流', '', '', '0']
        rows.append(dict(row_id=int(item['Id']), fields=fields, business_type='促销', expected_fields=old))
    address = client.get('/v1/customers/7/shipping-addresses')[1]['addresses'][1]

    def submit():
        status, report = client.post(base + '/shipping-observation', dict(expected_number='STRING-LINE'))
        assert status == 200
        return client.post(path, dict(request_id=str(uuid.uuid4()), customer_id=7, expected_number='STRING-LINE',
                           expected_contract_version=report['contract_version'],
                           expected_non_address_digest=report['non_address_digest'], rows=rows,
                           shipping_selection=dict(address_id=address['address_id'],
                                                   expected_address_version=address['address_version'])))

    contract = state.contracts[ident]
    for cells in contract['contract_rows']:
        cells[contract['columns'].index(keys[-1])] = 0
    first, second = contract['details']['contractlist']
    original = first['Id']
    for invalid in ('0' + original, '+' + original, original + ' ', '0', '9223372036854775808',
                    int(second['Id']), float(original), None):
        first['Id'] = invalid
        assert submit()[0] == 409
    first['Id'] = original
    for key in keys:
        old = first.pop(key)
        assert submit()[0] == 409
        first[key] = old
        index = contract['columns'].index(key)
        contract['columns'][index] = 'missing'
        assert submit()[0] == 409
        contract['columns'][index] = key
    assert not state.save_count_for(ident)
    status, result = submit()
    assert status == 200 and result['independently_verified'], result
    after = client.post(detail_path, dict(ord=ident))[1]['Data']
    assert json.loads(contract['creation_snapshot']) == receipt['Data']
    assert not system_zero_ids(receipt['Data'], after)
    freight_fixture(client, state, line)
    assert [row['Id'] for row in after['contractlist']] == [str(row['row_id']) for row in rows]
    assert all(row[keys[0]] == '促销' and fields.items() <= row.items() for row in after['contractlist'])
    assert len(after['addresslist']) == 1 and state.save_count_for(ident) == state.detail_applied[ident] == 1
    print('[string-lines] 8 个异常行键、10 个缺列反例零保存，双行补全与设址共落库一次')


def exercise(runtime, client_class, capabilities, free_port, encode):
    drift_cases(runtime, client_class)
    state = runtime.state
    client = client_class(runtime.bridge_url)
    schema = 'completion-submission/v1'
    assert capabilities(runtime.bridge_url)['completion']['submission_schema'] == schema
    address = client.get('/v1/customers/7/shipping-addresses')[1]['addresses'][1]
    prefix = 'sysIcusIInheritIdIidI'
    fields = {prefix + key: value for key, value in [('4023', '模拟物流'), ('4089', '合成政策'),
                                                      ('4090', '1'), ('4091', '1')]}
    old = dict.fromkeys([*fields, prefix + '4102'], '')
    for mode in ('normal', 'no_selection', 'submit_after', 'race_after', 'disconnect_apply'):
        line = dict(ProductName='模拟商品1', ProductCode='P001', Num=1, productUnitName='箱',
                    Price=90, Discount=1, Concessions=0, InvoiceTypeName='模拟票据', **old)
        status, receipt = client.post('/v1/openapi/sale/contract/add', dict(
            HTId=mode, Title=mode, CompanyId=7, CompanyName='样例客户', contractList=[line, line]))
        assert status == 200 and receipt['Code'] == 200
        ident = receipt['Data']['Ord']
        if mode == 'normal':
            state.contracts[ident].update(approval='审批通过', approver='')
        elif mode == 'no_selection':
            state.contracts[ident]['omit_approval'] = True
        base = f'/v1/contracts/{ident}'
        path = base + '/completion-submissions'
        status, observation = client.post(base + '/shipping-observation', dict(expected_number=mode))
        assert status == 200, observation
        original = state.contracts[ident]['details']['contractlist']
        rows = [dict(row_id=row['Id'], fields=fields, business_type='正常', expected_fields=old) for row in original]
        body = dict(request_id=str(uuid.uuid4()), customer_id=7, expected_number=mode,
                    expected_contract_version=observation['contract_version'],
                    expected_non_address_digest=observation['non_address_digest'], rows=rows)
        if mode != 'no_selection':
            body['shipping_selection'] = dict(address_id=address['address_id'],
                                              expected_address_version=address['address_version'])
        lookup = path + '/' + body['request_id']
        assert client.post(path, body, auth=False)[0] == client.get(lookup, auth=False)[0] == 401
        assert client.get(lookup)[0] == 404
        if mode == 'normal':
            for wrong in [dict(customer_id=8), dict(expected_contract_version='old'),
                          dict(expected_non_address_digest='bad'), dict(expected_number='other'),
                          dict(rows=[dict(rows[0], expected_fields=dict.fromkeys(old, 'other'))]),
                          dict(shipping_selection=dict(body['shipping_selection'], expected_address_version='old'))]:
                assert client.post(path, dict(body, request_id=str(uuid.uuid4()), **wrong))[0] == 409
            assert state.save_count_for(ident) == 0
        state.save_mode = mode
        status, reply = client.post(path, body)
        assert status == (200 if mode in ('normal', 'no_selection') else 202), reply
        assert reply['request_digest'] == hashlib.sha256(f'{schema}\n{ident}\n'.encode() + encode(body)).hexdigest()
        assert reply['schema'] == schema and reply['retry_allowed'] is False
        assert state.save_count_for(ident) == state.detail_applied[ident] == 1
        assert all(row[prefix + '4102'] == '正常' and fields.items() <= row.items() for row in original)
        assert bool(state.contracts[ident]['address_rows'][0][1]) == (mode != 'no_selection')
        if mode == 'normal':
            assert reply['state'] == 'confirmed' and reply['approval_required'] is False
            assert reply['approval_status'] is None and reply['approver_present'] is None
        if mode == 'submit_after':
            assert reply['state'] == 'pending' and not reply['independently_verified']
        if mode == 'disconnect_apply':
            assert reply['state'] == 'pending' and reply['upstream_report'] == 'unknown'
            runtime.proc.terminate()
            runtime.proc.wait(timeout=5)
        if mode in ('submit_after', 'disconnect_apply'):
            port = free_port()
            runtime.start_bridge(port)
            client = client_class(f'http://127.0.0.1:{port}')
        before = dict(state.counters)
        assert client.get(lookup) == client.post(path, body) == (status, reply)
        assert client.post(path, dict(body, customer_id=8))[0] == 409
        if status == 202:
            assert client.post(path, dict(body, request_id=str(uuid.uuid4())))[0] == 409
        assert before == state.counters
    print('[completion] 5 个合同，5 次发送，5 次落库，4 次同表设址，重放零出站')

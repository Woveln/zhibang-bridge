import uuid
import hashlib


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
    assert [row['Id'] for row in after['contractlist']] == [str(row['row_id']) for row in rows]
    assert all(row[keys[0]] == '促销' and fields.items() <= row.items() for row in after['contractlist'])
    assert len(after['addresslist']) == 1 and state.save_count_for(ident) == state.detail_applied[ident] == 1
    print('[string-lines] 8 个异常行键、10 个缺列反例零保存，双行补全与设址共落库一次')


def exercise(runtime, client_class, capabilities, free_port, encode):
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
            state.contracts[ident].update(approval='待审批', approver='模拟审批人')
            assert client.post(path, dict(body, request_id=str(uuid.uuid4())))[0] == 409
            state.contracts[ident].update(approval='无需审批', approver='')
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
        if mode == 'submit_after':
            assert reply['state'] == 'approval_pending' and reply['approval_status'] == '待审批'
            assert reply['approver_present'] and reply['independently_verified'] and not reply['ok']
        if mode == 'disconnect_apply':
            assert reply['state'] == 'pending' and reply['upstream_report'] == 'unknown'
            runtime.proc.terminate()
            runtime.proc.wait(timeout=5)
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

"""Isolated, synthetic request ledger for the one-shot candidate."""
import json
import subprocess
import sys
import threading
from urllib.parse import parse_qs, urlsplit

import loopback as mock


class Handler(mock.LoopbackHandler):
    def _handle_address_list_ajax(self, query, body):
        if self.server.rejections:
            self.server.rejections -= 1
            self._send(401)
            return
        super()._handle_address_list_ajax(query, body)

    def parse_request(self):
        if not super().parse_request():
            return False
        url = urlsplit(self.path)
        query = parse_qs(url.query)
        ledger.append((self.command, url.path, query.get('company') or query.get('ord')))
        return True

    def _send_json(self, status, value):
        if 'rows' in value and 'company=7' in self.path:
            for key, owner in self.server.owners:
                value['headers'] = [*value['headers'], dict(dbname=key)]
                value['rows'] = [[*row, owner] for row in value['rows']]
        if 'rows' in value and self.server.error_on_second and 'company=8' in self.path:
            value.update(self.server.error_on_second)
        if 'rows' in value and not value['rows']:
            value['page'].update(pageindex=0, pagesize=0)
        super()._send_json(status, value)


def page(contract):
    return dict(original(contract), ord=contract['ord'])


original = mock.contract_page_root
mock.contract_page_root = page
ledger = []
login = [('POST', '/sysn/view/init/login.ashx', None), ('POST', '/SYSA/checkin2.asp', None)]
lists = login + [(method, mock.CUSTOMER_ADDRESSES_PATH, [customer])
                 for customer in ['7', '8'] for method in ['GET', 'POST']]
detail = lists + [('GET', mock.CONTRACT_DETAILS_PATH, ['48'])]
keys = ['recipient', 'mobile', 'phone', 'address', 'postal_code']
sample = dict(customers=[7, 8], contract=48, selected='102', rows=[
    dict(key='101', snapshot=dict(zip(keys, ['甲', '001', '011', '示例甲', '021']))),
    dict(key='102', snapshot=dict(zip(keys, ['乙', '002', '012', '示例乙', '022'])))])


def check(expected, success=False, contract=True, customers='7,8'):
    ledger.clear()
    command = [sys.argv[1], '--shipping-readonly']
    if contract:
        command.append('--contract-loopback')
    env = dict(ZB_BASE_URL=f'http://127.0.0.1:{server.server_port}', ZB_SAVE_USER='fixture',
               ZB_SAVE_PASSWORD='fixture', ZB_SAMPLE_CUSTOMERS=customers,
               ZB_SAMPLE_CONTRACT='48', ZB_STATE_DIR='/dev/null/unused')
    result = subprocess.run(command, env=env, input=json.dumps(sample), text=True,
                            capture_output=True, timeout=8)
    assert ledger == expected, ledger
    assert (result.returncode == 0) == success, result.stderr
    assert '示例' not in result.stderr + result.stdout
    if success:
        assert json.loads(result.stdout) == dict(address_counts=[2, len(sample.get('second_rows', []))],
                                                contract_checked=contract, write_allowed=False)


with mock.LoopbackServer(('127.0.0.1', 0), Handler) as server:
    state = server.loopback_state = mock.LoopbackState()
    server.rejections = 0
    server.error_on_second = None
    server.owners = []
    threading.Thread(target=server.serve_forever, daemon=True).start()
    first = ['101', '甲', '001', '011', '示例甲', '021', '']
    second = ['102', '乙', '002', '012', '示例乙', '022', '']
    state.addresses = {7: [second, first], 8: []}
    bill = state.contracts[48]
    bill['address_rows'] = [[*second, '0']]
    check(lists, True, False)
    for invalid in ['0101', '101abc', '+101', '0', '18446744073709551616']:
        sample['rows'][0]['key'] = invalid
        check([], contract=False)
    sample['rows'][0]['key'] = '101'
    for invalid in ['101 ', '0101', '101abc', '__json:{"fieldvalue":"101"}']:
        first[0] = invalid
        check(lists[:4], contract=False)
    first[0] = '101'
    for server.owners in [[('CustomerId', 8)], [('Company', 7), ('CompanyId', 7)],
                          [('Company', 7), ('CustomerId', 8)]]:
        check(lists[:4], contract=False)
    server.owners = []
    server.error_on_second = dict(SystemErrorSign=True, Message='无权限')
    check(lists, contract=False)
    server.error_on_second = None
    server.rejections = 1
    check(lists[:4] + login + lists[3:], True, False)
    server.rejections = 2
    check(lists[:4] + login + lists[3:4], False, False)
    check(detail, True)
    check([], customers='8,7')
    state.addresses[8] = [second]
    check(lists)
    sample['second_rows'] = [sample['rows'][1]]
    check([])
    third = ['103', '丙', '003', '013', '示例丙', '023', '']
    sample['second_rows'] = [dict(key='103', snapshot=dict(zip(keys, third[1:6])))]
    check(lists)
    state.addresses[8] = [third]
    check(lists, True, False)
    for error in [dict(SystemErrorSign=True), dict(Message='无权限'), dict(error={}), dict(success=False)]:
        server.error_on_second = error
        check(lists, contract=False)
    server.error_on_second = None
    del sample['second_rows']
    state.addresses[8] = []
    for invalid in [[], [first, first], [first, ['102', '乙', '', '', '', '', '']],
                    [first, [*second[:5], '023', '']]]:
        state.addresses[7] = invalid
        check(lists[:4])
    state.addresses[7] = [first, second]
    for field, value in [('customer_id', 8), ('ord', 49)]:
        old = bill[field]
        bill[field] = value
        check(detail)
        bill[field] = old
    for index in range(6):
        bill['address_rows'] = [[*second, '0']]
        bill['address_rows'][0][index] = first[index]
        check(detail)
    bill['address_rows'] = [['102', '乙', '', '', '', '', '', '0']]
    check(detail)
    server.shutdown()
    print('OK lists=6 detail=7 first_callback_401=9 repeated_401_stop=7 save=0')

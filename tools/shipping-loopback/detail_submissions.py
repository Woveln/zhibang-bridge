import hashlib
import json
import base64
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def upgrade(runtime, client_class, free_port, encode, new_binary, old_binary=None):
    directory = Path(runtime.env['ZB_STATE_DIR']) / 'shipping-writes-v1'
    body = dict(request_id=str(uuid.uuid4()), rows=[dict(row_id=64, fields={'sysIcusIInheritIdIidI4023': '模拟物流'})])
    path = '/v1/contracts/712/detail-submissions'
    runtime.state.contracts[712] = runtime.state._new_contract(712, 'DEMO', 7, '样例', '')
    runtime.state.contracts[712]['contract_rows'] = [['65', '2']]
    if old_binary:
        runtime.proc.terminate()
        runtime.proc.wait(timeout=4)
        runtime.bridge_bin = old_binary
        runtime.env['ZB_BASE_URL'] = runtime.mock_url + '/.'
        port = free_port()
        process, _ = runtime.start_bridge(port)
        assert client_class(f'http://127.0.0.1:{port}').post(path, body)[0] == 400
        process.terminate()
        process.wait(timeout=4)
    else:
        directory.mkdir(parents=True, exist_ok=True)
        raw = json.dumps(['detail-submission/v1', runtime.mock_url + '/.', 'loopback', body['request_id']], separators=(',', ':'))
        claim = hashlib.sha256(raw.encode()).hexdigest()
        value = hashlib.sha256(b'detail-submission/v1\n712\n' + encode(body)).hexdigest()
        (directory / (claim + '.claim')).write_text(value)
        stem = base64.urlsafe_b64encode(hashlib.sha256((runtime.mock_url + '\n712').encode()).digest()).decode().rstrip('=')
        (directory / (stem + '.lock')).touch()
    assert len(list(directory.glob('*.claim'))) == 1
    assert not list(directory.glob('*.detail-v1'))
    runtime.bridge_bin = new_binary
    for suffix in ['', '/./.']:
        runtime.env['ZB_BASE_URL'] = runtime.mock_url + suffix
        port = free_port()
        runtime.start_bridge(port)
        client = client_class(f'http://127.0.0.1:{port}')
        before = dict(runtime.state.counters)
        assert client.post('/v1/contracts/713/detail-submissions', body)[0] == 409
        assert client.post('/v1/contracts/714/detail-submissions', dict(body, request_id=str(uuid.uuid4())))[0] == 409
        assert client.get(path + '/' + body['request_id'])[0] == 404
        assert before == runtime.state.counters
        assert not runtime.state.detail_applied


def exercise(runtime, client_class, capabilities, free_port, encode):
    state = runtime.state
    client = client_class(runtime.bridge_url)
    assert capabilities(runtime.bridge_url)['detail']['submission_schema'] == 'detail-submission/v1'
    logistics = 'sysIcusIInheritIdIidI4023'
    business = 'sysIcusIInheritIdIidI4102'
    directory = Path(runtime.env['ZB_STATE_DIR']) / 'shipping-writes-v1'

    def prepare(number):
        bill = state._new_contract(number, 'DEMO', 7, '样例', '')
        bill['columns'] = ['id', logistics, business]
        bill['contract_rows'] = [['64', '', '正常']]
        bill['details'] = {'contractlist': [{'Id': 64, logistics: '', business: '正常'}]}
        state.contracts[number] = bill
        return f'/v1/contracts/{number}/detail-submissions', dict(
            request_id=str(uuid.uuid4()), business_type='赠送', rows=[dict(row_id=64, fields={logistics: '模拟物流'})])

    path, body = prepare(501)
    lookup = path + '/' + body['request_id']
    assert client.get(lookup, auth=False)[0] == client.post(path, body, auth=False)[0] == 401
    assert client.get(lookup)[0] == 404
    assert client.post(path, dict(body, request_id='BAD'))[0] == 400
    assert client.post(path, dict(body, rows=body['rows'] * 2))[0] == 400
    status, result = client.post(path, body)
    assert status == 200 and result['state'] == 'confirmed', result
    assert result['request_digest'] == hashlib.sha256(b'detail-submission/v1\n501\n' + encode(body)).hexdigest()
    assert result['actual_save_count'] is None and result['attempted'] and result['independently_verified']
    assert result['upstream_report'] == 'saved' and not result['retry_allowed']
    before = dict(state.counters)
    assert client.get(lookup) == client.post(path, body) == (status, result)
    assert client.post(path, dict(reversed(list(body.items()))))[0] == 409
    assert client.post(prepare(590)[0], body)[0] == 409
    assert before == state.counters and state.detail_applied[501] == 1
    runtime.env['ZB_BASE_URL'] = runtime.mock_url + '/.'
    alias_port = free_port()
    runtime.start_bridge(alias_port)
    alias = client_class(f'http://127.0.0.1:{alias_port}')
    before = dict(state.counters)
    assert alias.post(path, body) == (status, result)
    assert alias.post(prepare(592)[0], body)[0] == 409
    assert state.counters == before and state.detail_applied.get(592, 0) == 0
    assert client.post(prepare(593)[0], body)[0] == 409
    assert state.counters == before and state.detail_applied.get(593, 0) == 0
    runtime.env['ZB_BASE_URL'] = runtime.mock_url
    legacy = path.replace('detail-submissions', 'detail-fields')
    assert client.post(legacy, body)[0] == 400
    assert client.post(legacy, dict(rows=body['rows']))[1]['report']['saved']
    assert state.detail_applied[501] == 2
    path_failed, failed = prepare(594)
    failed['rows'][0]['row_id'] = 999
    assert client.post(path_failed, failed)[0] == 400
    path_other, other = prepare(595)
    assert client.post(path_other, other)[0] == 200
    assert client.post(path_other, failed)[0] == 409
    assert state.save_count_for(594) == 0 and state.detail_applied[595] == 1

    for number, key in enumerate(['64', '064', '+65', '65 '], 600):
        path, body = prepare(number)
        bill = state.contracts[number]
        bill['contract_rows'].append([key, '', '正常'])
        bill['details']['contractlist'].append({'Id': 65})
        assert client.post(path, body)[0] >= 400
        assert state.save_count_for(number) == state.detail_applied.get(number, 0) == 0
    for number, case in enumerate(['alias', 'extra', 'missing', 'changed', 'same'], 610):
        path, body = prepare(number)
        bill = state.contracts[number]
        lines = bill['details']['contractlist']
        if case == 'alias':
            lines[0]['id'] = 99
        if case in ('missing', 'changed', 'same'):
            bill['contract_rows'].append(['65', '', '正常'])
        if case in ('extra', 'changed', 'same'):
            lines.append({'Id': 66 if case == 'changed' else 65})
        status, result = client.post(path, body)
        assert status == (200 if case == 'same' else 202), result
        assert result['independently_verified'] == (case == 'same')
        assert client.post(path, body) == (status, result)
        assert state.save_count_for(number) == state.detail_applied[number] == 1

    for number, mode in enumerate(['timeout_apply', 'timeout_no_apply', 'disconnect_apply',
                                   'login_apply', 'redirect', 'readback_mismatch', 'duplicate', 'uncertain'], 502):
        path, body = prepare(number)
        state.save_mode = mode
        status, result = client.post(path, body)
        assert status == 202 and result['state'] == 'pending' and not result['ok'], (mode, result)
        applied = mode in ('timeout_apply', 'disconnect_apply', 'login_apply')
        assert state.save_count_for(number) == 1 and state.detail_applied.get(number, 0) == int(applied)
        assert result['readback_matches'] is applied and result['actual_save_count'] is None
        assert (result['upstream_report'] == 'saved') == (mode == 'readback_mismatch')
        before = dict(state.counters)
        assert client.post(path, body) == client.get(path + '/' + body['request_id']) == (status, result)
        assert client.post(path, dict(body, request_id=str(uuid.uuid4())))[0] == 409
        assert client.post(path.replace('detail-submissions', 'detail-fields'), dict(rows=body['rows']))[0] == 409
        assert before == state.counters

    port = free_port()
    runtime.start_bridge(port)
    peer = client_class(f'http://127.0.0.1:{port}')
    assert peer.get(path + '/' + body['request_id']) == (status, result)
    files = set(directory.glob('*.detail-v1'))
    path, body = prepare(510)
    state.save_mode = 'slow_apply'
    with ThreadPoolExecutor(max_workers=1) as pool:
        pending = pool.submit(client.post, path, body)
        deadline = time.monotonic() + 3
        while not state.save_count_for(510) and time.monotonic() < deadline:
            time.sleep(.01)
        assert state.detail_applied[510] == 1
        locked = dict(state.counters)
        assert peer.post(prepare(591)[0], body)[0] == 409
        assert locked == state.counters
        assert peer.post(path, body)[0] == 409
        assert client.post(path, dict(body, request_id=str(uuid.uuid4())))[0] == 409
        runtime.proc.kill()
        runtime.proc.wait(timeout=4)
        state.release_slow_save.set()
        assert pending.exception() is not None
    before = dict(state.counters)
    lookup = path + '/' + body['request_id']
    status, result = peer.get(lookup)
    assert status == 202 and result['attempted'] is None and result['actual_save_count'] is None
    assert peer.post(path, body) == (status, result)
    assert peer.post(path, dict(body, request_id=str(uuid.uuid4())))[0] == 409
    [record] = set(directory.glob('*.detail-v1')) - files
    record.write_bytes(b'broken')
    assert peer.get(lookup)[0] == peer.post(path, body)[0] == 409
    record.unlink()
    assert peer.post(path, dict(body, request_id=str(uuid.uuid4())))[0] == 409
    assert state.counters == before and state.save_count_for(510) == 1

"""仅对脱敏的浏览器观测做离线检查。没有网络、凭据、选人或提交操作。"""
import json
import sys


from address_evidence import positive, unique, valid_status


def binding_matches(observation, event):
    return (positive(observation.get('ord')) and positive(observation.get('customer_id'))
            and positive(observation.get('operator_id'))
            and all(type(event.get(k)) is int and event[k] == observation[k]
                    for k in ('ord', 'customer_id', 'operator_id'))
            and isinstance(observation.get('number'), str) and bool(observation['number'].strip())
            and observation['number'] == event.get('number'))


def check(evidence):
    """原样比对两次规范化的节点观测，不能用此结果授权 POST。"""
    def result(reason):
        return {'reason': reason, 'write_allowed': False, 'verified_submission': False}

    before = evidence['target']
    if not valid_status(evidence) or not valid_status(before):
        return result('invalid_evidence')
    if not binding_matches(before, before):
        return result('invalid_target')
    approver = before['approver_id']
    if not positive(approver):
        return result('invalid_approver')
    previous = None
    if not isinstance(evidence['observations'], list) or len(evidence['observations']) != 2:
        return result('missing_recheck')
    for page in evidence['observations']:
        if not binding_matches(before, page):
            return result('identity_conflict')
        if (page['SpStatus'] not in ('未审核', '无需审批') or page['addresslist'] != []
                or page.get('CurSp') != ''):
            return result('state_conflict')
        if not valid_status(page):
            return result('invalid_evidence')
        if not positive(page.get('approver_id')) or page['approver_id'] != approver:
            return result('approver_conflict')
        lines = page['contractlist']
        if not isinstance(lines, list) or not lines:
            return result('missing_lines')
        seen = set()
        for line in lines:
            if not positive(line.get('Id')) or line['Id'] in seen:
                return result('line_conflict')
            seen.add(line['Id'])
            logistics = line.get('sysIcusIInheritIdIidI4023')
            if not isinstance(logistics, str) or not logistics.strip():
                return result('missing_logistics')
        stages = page['stages']
        if not isinstance(stages, list) or len(stages) != 1:
            return result('ambiguous_stage')
        stage = stages[0]
        if (not positive(stage.get('node_id')) or stage['mode'] != '单审'
                or stage['control'] != 'newApprovers_0'):
            return result('unsupported_stage')
        options = stage['options']
        if not isinstance(options, list):
            return result('invalid_options')
        keys = set()
        for option in options:
            key = option['value']
            if key == '' and not option['label'].strip():
                continue
            if (not isinstance(key, str) or not key.isascii() or not key.isdecimal()
                    or key.startswith('0') or key in keys or not option['label'].strip()):
                return result('invalid_options')
            keys.add(key)
            if key == str(approver) and option['disabled'] is not False:
                return result('approver_disabled')
        if str(approver) not in keys:
            return result('approver_absent')
        snapshot = json.dumps(page, sort_keys=True, allow_nan=False)
        if previous is not None and previous != snapshot:
            return result('observation_changed')
        previous = snapshot
    return result('candidate_observed_only')


def evaluate(evidence):
    try:
        return check(evidence)
    except (ValueError, KeyError, TypeError, AttributeError):
        return {'reason': 'invalid_evidence', 'write_allowed': False, 'verified_submission': False}


def parse(raw):
    try:
        return evaluate(json.loads(raw, object_pairs_hook=unique))
    except (ValueError, RecursionError):
        return evaluate({})


def self_test():
    target = {'ord': 48, 'customer_id': 7, 'number': 'DEMO-48', 'operator_id': 31, 'approver_id': 32}
    option = {'value': '32', 'label': '模拟人员', 'disabled': False}
    stage = {'node_id': 71, 'mode': '单审', 'control': 'newApprovers_0',
             'options': [{'value': '', 'label': ' '}, option]}
    page = {**target, 'SpStatus': '无需审批', 'CurSp': '', 'stages': [stage], 'addresslist': [],
            'contractlist': [{'Id': 1, 'sysIcusIInheritIdIidI4023': '模拟物流'}]}
    evidence = {'target': target, 'observations': [page, page]}
    raw = json.dumps(evidence)
    assert parse(raw.replace('"CurSp":', '"CurSp":"other","CurSp":'))['reason'] == 'invalid_evidence'
    assert parse(raw.replace('"approver_id": 32, "SpStatus"', '"SpStatus"'))['reason'] == 'approver_conflict'
    for changes, reason in [
        ({}, 'candidate_observed_only'),
        ({'operator_id': 32}, 'identity_conflict'),
        ({'customer_id': 8}, 'identity_conflict'),
        ({'SpStatus': '待审批'}, 'state_conflict'),
        ({'CurSp': '已有审批人'}, 'state_conflict'),
        ({'CurSp': None}, 'state_conflict'),
        ({'approver_id': 33}, 'approver_conflict'),
        ({'contractlist': page['contractlist'] + [{'Id': 2}]}, 'missing_logistics'),
        ({'stages': [stage, stage]}, 'ambiguous_stage'),
        ({'stages': [{**stage, 'options': [option, option]}]}, 'invalid_options'),
        ({'stages': [{**stage, 'options': [{**option, 'value': '31'}]}]}, 'approver_absent'),
        ({'stages': [{**stage, 'options': [{**option, 'disabled': True}]}]}, 'approver_disabled'),
        ({'stages': [{**stage, 'node_id': 72}]}, 'observation_changed'),
    ]:
        outcome = evaluate({'target': target, 'observations': [page, {**page, **changes}]})
        if outcome != {'reason': reason, 'write_allowed': False, 'verified_submission': False}:
            raise AssertionError(reason)


if __name__ == '__main__':
    if sys.argv[1:] == ['--self-test']:
        self_test()
    else:
        result = parse(sys.stdin.buffer.read())
        print(json.dumps(result))
        sys.exit(0 if result['reason'] == 'candidate_observed_only' else 1)

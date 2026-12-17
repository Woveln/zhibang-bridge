"""仅离线比较已加载的页面字段，不发请求、不输出地址、不授权生产读取。"""
import json
import sys


def positive(value):
    return type(value) is int and 0 < value < 2**64


def text(value):
    return isinstance(value, str) and bool(value.strip())


def valid_status(data):
    expected = {'systemerrorsign': False, 'message': '', 'msg': '', 'error': '',
                'errormessage': '', 'success': True, 'ok': True, 'code': 200}
    for key, value in data.items():
        name = key.strip().casefold()
        if name in expected and (type(value) is not type(expected[name]) or value != expected[name]):
            return False
    return True


def management_rows(callbacks):
    required = {'id', 'Company', 'Customer', 'Supplier', 'AreaId', 'Receiver',
                'Mobile', 'Phone', 'Zip', 'Address'}
    if not isinstance(callbacks, list):
        raise ValueError()
    results = []
    for callback in callbacks:
        if not valid_status(callback):
            raise ValueError()
        page = callback['page']
        expected = dict(pageindex=1, pagesize=10, recordcount=1, pagecount=1)
        if any(not positive(page[key]) or page[key] != value for key, value in expected.items()):
            raise ValueError()
        headers, rows = callback['headers'], callback['rows']
        if not isinstance(headers, list) or not isinstance(rows, list) or len(rows) != 1:
            raise ValueError()
        names = [header['dbname'] for header in headers]
        if (not all(text(name) for name in names) or not required.issubset(names)
                or len({name.strip().casefold() for name in names}) != len(names)
                or not isinstance(rows[0], list) or len(rows[0]) != len(names)):
            raise ValueError()
        results.append(dict(zip(names, rows[0])))
    return results


def compare(data):
    if not valid_status(data):
        return 'invalid_evidence'
    if 'management_callbacks' in data:
        if 'management' in data:
            return 'ambiguous_management'
        data = dict(data, management=management_rows(data['management_callbacks']))
    customers = data['customers']
    if (not isinstance(customers, list) or len(customers) != 2
            or not all(map(positive, customers)) or customers[0] == customers[1]):
        return 'invalid_customers'
    managed = {}
    if not isinstance(data['management'], list):
        return 'invalid_management'
    for row in data['management']:
        if not positive(row['id']) or row['id'] in managed:
            return 'management_key_conflict'
        managed[row['id']] = row
    selected = data['selection']
    if (not isinstance(selected, list) or len(selected) != 2
            or not all(isinstance(rows, list) for rows in selected) or len(selected[0]) != 2):
        return 'invalid_selection'
    seen = set()
    prefix_differs = False
    for customer, rows in zip(customers, selected):
        for source in rows:
            key = source['id']
            if not positive(key) or key in seen or key not in managed:
                return 'selection_key_conflict'
            seen.add(key)
            target = managed[key]
            for row in (source, target):
                if not valid_status(row):
                    return 'invalid_evidence'
                owners = [value for name, value in row.items()
                          if name.strip().casefold() in ('company', 'companyid', 'customerid')]
                if len(owners) > 1 or (owners and not (
                        (positive(owners[0]) and owners[0] == customer) or owners[0] == str(customer))):
                    return 'owner_conflict'
            if (not positive(target['Company']) or target['Company'] != customer
                    or not text(target['Customer']) or target['Supplier'] != ''):
                return 'owner_conflict'
            if (not positive(source['areaId']) or not positive(target['AreaId'])
                    or target['AreaId'] != source['areaId']):
                return 'area_conflict'
            for name in ('Receiver', 'Mobile', 'Phone', 'Zip'):
                if not text(target[name]) or target[name] != source[name.lower()]:
                    return 'contact_conflict'
            detail = source['address']
            if not text(detail):
                return 'detail_conflict'
            for full in (source['AllAddress'], target['Address']):
                if (not text(full) or not full.endswith(detail) or full.count(detail) != 1
                        or not full[:-len(detail)].strip()):
                    return 'detail_conflict'
            prefix_differs |= source['AllAddress'] != target['Address']
    if seen != managed.keys():
        return 'extra_management_row'
    return 'prefix_unverified' if prefix_differs else 'fields_match_only'


def unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError()
    return result


def main():
    try:
        reason = compare(json.load(sys.stdin, object_pairs_hook=unique))
    except (ValueError, KeyError, TypeError, AttributeError, RecursionError):
        reason = 'invalid_evidence'
    print(json.dumps(dict(reason=reason, ownership_verified=False, read_allowed=False, write_allowed=False)))
    return 0 if reason == 'fields_match_only' else 1


if __name__ == '__main__':
    sys.exit(main())

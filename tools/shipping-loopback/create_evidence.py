"""离线检查单次新增的直接响应。仅输出结构判断，不授权任何写入。"""
import json
import sys

from address_evidence import positive, unique, valid_status


def classify(event):
    if not valid_status(event):
        return 'unsupported_response'
    if event.get('source') != 'final_response' or event.get('redirected') is not False:
        return 'indirect_response'
    if not positive(event.get('submissions')) or event['submissions'] != 1:
        return 'submission_uncertain'
    if not positive(event.get('status')) or event['status'] != 200:
        return 'http_uncertain'
    body = event['body']
    if not isinstance(body, dict) or not positive(body.get('Code')) or body['Code'] != 200:
        return 'unsupported_response'
    if body.get('Msg', '') not in ('', '成功', '保存成功', '操作成功'):
        return 'unsupported_response'
    data = body.get('Data')
    if not isinstance(data, dict) or not positive(data.get('Ord')):
        return 'missing_direct_ord'
    if set(body) - {'Code', 'Data', 'Msg'} or set(data) - {'Ord', 'HTID', 'HTId', 'CompanyId', 'CompanyName'}:
        return 'unknown_schema'
    if event.get('channel') == 'web_add':
        return 'web_schema_unverified'
    if event.get('channel') != 'openapi_add':
        return 'unknown_channel'
    if not positive(data.get('CompanyId')) or not positive(event.get('customer_id')):
        return 'missing_customer'
    number = event.get('number')
    if (not isinstance(number, str) or not number.strip() or number != number.strip()
            or data.get('HTID') != number or data.get('HTId') != number
            or data['CompanyId'] != event['customer_id']):
        return 'binding_conflict'
    return 'candidate_only'


def evaluate(raw):
    try:
        reason = classify(json.loads(raw, object_pairs_hook=unique))
    except (ValueError, KeyError, TypeError, AttributeError, RecursionError):
        reason = 'invalid_evidence'
    return dict(reason=reason, ownership_verified=False, write_allowed=False, retry_allowed=False)


if __name__ == '__main__':
    result = evaluate(sys.stdin.buffer.read())
    print(json.dumps(result))
    sys.exit(0 if result['reason'] == 'candidate_only' else 1)

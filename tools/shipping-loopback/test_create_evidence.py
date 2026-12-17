import json
import unittest

from create_evidence import evaluate


class ReceiptTest(unittest.TestCase):
    def test_direct_response(self):
        data = dict(Ord=48, HTID='DEMO', HTId='DEMO', CompanyId=7)
        event = dict(channel='openapi_add', source='final_response', redirected=False,
                     submissions=1, status=200, number='DEMO', customer_id=7,
                     body=dict(Code=200, Data=data))
        for change, expected in [({}, 'candidate_only'),
                                 (dict(channel='web_add'), 'web_schema_unverified'),
                                 (dict(source='lookup'), 'indirect_response'),
                                 (dict(redirected=True), 'indirect_response'),
                                 (dict(submissions=2), 'submission_uncertain'),
                                 (dict(body='保存成功'), 'unsupported_response'),
                                 (dict(channel='web_add', body='<ajaxscript>ord=0;id=0;location="ContractSimpleList.ashx"</ajaxscript>'), 'unsupported_response'),
                                 (dict(body=dict(Code=200, Data=None)), 'missing_direct_ord'),
                                 (dict(customer_id=8), 'binding_conflict')]:
            result = evaluate(json.dumps(dict(event, **change)))
            self.assertEqual(result, dict(reason=expected, ownership_verified=False,
                                          write_allowed=False, retry_allowed=False))
        raw = json.dumps(event)
        for message in ['保存失败', {'error': '失败'}, None, False, ['成功']]:
            body = dict(event['body'], Msg=message)
            self.assertEqual(evaluate(json.dumps(dict(event, body=body)))['reason'], 'unsupported_response')
        self.assertEqual(evaluate(raw.replace('"Ord": 48', '"Ord": 49, "Ord": 48'))['reason'],
                         'invalid_evidence')
        for invalid in [True, 0, -1, '48', 48.0, None]:
            data['Ord'] = invalid
            self.assertEqual(evaluate(json.dumps(event))['reason'], 'missing_direct_ord')


if __name__ == '__main__':
    unittest.main()

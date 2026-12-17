import unittest
from copy import deepcopy

from address_evidence import compare


class EvidenceTest(unittest.TestCase):
    def setUp(self):
        self.source = dict(id=11, areaId=13, receiver='样例', mobile='001', phone='002',
                           zip='003', address='示例路', AllAddress='示例区 示例路')
        self.target = dict(id=11, Company=7, Customer='样例客户', Supplier='', AreaId=13,
                           Receiver='样例', Mobile='001', Phone='002', Zip='003', Address='示例区 示例路')
        self.data = dict(customers=[7, 8], selection=[[self.source, dict(self.source, id=12)], []],
                         management=[dict(self.target, id=12), self.target])

    def test_contradictory_owner(self):
        for alias in ('CompanyId', 'CustomerId', ' customerID '):
            self.target[alias] = 7
            self.assertEqual(compare(self.data), 'owner_conflict')
            del self.target[alias]
        self.source['CustomerId'] = '7'
        self.assertEqual(compare(self.data), 'fields_match_only')
        self.source['CompanyId'] = 7
        self.assertEqual(compare(self.data), 'owner_conflict')
        del self.source['CompanyId'], self.source['CustomerId']
        for row in (self.source, self.target):
            row['CompanyId'] = 8
            self.assertEqual(compare(self.data), 'owner_conflict')
            del row['CompanyId']

    def test_two_customers(self):
        self.assertEqual(compare(self.data), 'fields_match_only')
        self.data['selection'][1].append(dict(self.source, id=13))
        self.data['management'].append(dict(self.target, id=13, Company=8, Customer='另一客户'))
        self.assertEqual(compare(self.data), 'fields_match_only')
        self.data['selection'][1][0]['id'] = 11
        self.assertEqual(compare(self.data), 'selection_key_conflict')

    def test_callback_shape_and_pagination(self):
        callbacks = []
        for row in self.data.pop('management'):
            names = sorted(row, reverse=bool(callbacks))
            callbacks.append(dict(headers=[dict(dbname=name) for name in names],
                                  rows=[[row[name] for name in names]],
                                  page=dict(pageindex=1, pagesize=10, recordcount=1, pagecount=1)))
        self.data['management_callbacks'] = callbacks
        self.assertEqual(compare(self.data), 'fields_match_only')
        for error in [dict(SystemErrorSign=True), dict(Message='无权限'), dict(error={})]:
            bad = deepcopy(self.data)
            bad['management_callbacks'][0].update(error)
            with self.assertRaises(ValueError):
                compare(bad)
        for field, value in [('recordcount', 2), ('pageindex', True), ('pagecount', 2), ('pagesize', 0)]:
            bad = deepcopy(self.data)
            bad['management_callbacks'][0]['page'][field] = value
            with self.assertRaises(ValueError):
                compare(bad)
        for name in ['Company', ' company ', 'ID']:
            bad = deepcopy(self.data)
            callback = bad['management_callbacks'][0]
            callback['headers'].append(dict(dbname=name))
            callback['rows'][0].append(7)
            with self.assertRaises(ValueError):
                compare(bad)
        callbacks[0]['rows'][0].pop()
        with self.assertRaises(ValueError):
            compare(self.data)

    def test_conflicts(self):
        for key, value, reason in [('id', 12, 'management_key_conflict'), ('Company', 8, 'owner_conflict'),
                                   ('Supplier', '供应商', 'owner_conflict'), ('Supplier', None, 'owner_conflict'),
                                   ('Company', '7', 'owner_conflict'), ('Customer', '', 'owner_conflict'),
                                   ('AreaId', 14, 'area_conflict'), ('Address', '另一区 示例路', 'prefix_unverified'),
                                   ('Address', '示例区 另一路', 'detail_conflict')] + [
                                       (name, '变更', 'contact_conflict') for name in ('Receiver','Mobile','Phone','Zip')]:
            with self.subTest(key=key):
                data = deepcopy(self.data)
                data['management'][1][key] = value
                self.assertEqual(compare(data), reason)
                self.assertEqual(data['selection'][0][0]['AllAddress'], '示例区 示例路')


if __name__ == '__main__':
    unittest.main()

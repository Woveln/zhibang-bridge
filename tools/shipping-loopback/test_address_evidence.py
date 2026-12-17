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

    def test_two_customers(self):
        self.assertEqual(compare(self.data), 'fields_match_only')
        self.data['selection'][1].append(dict(self.source, id=13))
        self.data['management'].append(dict(self.target, id=13, Company=8, Customer='另一客户'))
        self.assertEqual(compare(self.data), 'fields_match_only')
        self.data['selection'][1][0]['id'] = 11
        self.assertEqual(compare(self.data), 'selection_key_conflict')

    def test_conflicts(self):
        for key, value, reason in [('id', 12, 'management_key_conflict'), ('Company', 8, 'owner_conflict'),
                                   ('Supplier', '供应商', 'owner_conflict'), ('Customer', '', 'owner_conflict'),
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

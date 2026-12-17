"""仅用于隔离回环的同品拆赠回读。"""

import re
from decimal import Decimal
from fractions import Fraction


FIELDS = tuple('sysIcusIInheritIdIidI' + suffix for suffix in ('4102', '4089', '4023', '4090', '4091'))


def item(quantity, gift):
    values = ('赠送' if gift else '促销', '合成政策', '模拟物流', '1', str(quantity))
    return dict(ProductName='模拟商品1', ProductCode='P001', productUnitName='箱',
                Num=quantity, Price=0 if gift else 90, Discount=1, Concessions=0,
                InvoiceTypeName='模拟票据', IsGift=gift, **dict(zip(FIELDS, values)))


def valid_freight(line, quantity):
    unit, total = (line.get(key) for key in FIELDS[-2:])
    return (type(quantity) is int and quantity > 0
            and all(isinstance(value, str) and re.fullmatch(r'[0-9]+(?:\.[0-9]+)?', value)
                    for value in (unit, total))
            and quantity * Fraction(unit) == Fraction(total))


def matches(request, rows, ord_value):
    expected = {}
    ids = set()
    for line in request:
        if (not valid_freight(line, line.get('Num')) or type(line.get('IsGift')) is not bool
                or line.get(FIELDS[0]) != ('赠送' if line['IsGift'] else '促销')):
            return False
        signature = (line['ProductCode'], line['productUnitName'], line['Num'], line['Price'],
                     str(line['Concessions']), '是' if line['IsGift'] else '否')
        if signature in expected:
            return False
        expected[signature] = line
    for row in rows:
        ident = row.get('Id')
        if (type(ident) is not int or ident <= 0 or ident in ids or row.get('Ord') != ord_value
                or not valid_freight(row, row.get('num1')) or type(row.get('priceAfterTax')) is not int):
            return False
        ids.add(ident)
        signature = tuple(row.get(key) for key in
                          ('Order1', 'UnitName', 'num1', 'priceAfterTax', 'concessions', 'IsGift'))
        line = expected.pop(signature, None)
        if line is None or any(row.get(key) != line[key] for key in FIELDS):
            return False
    return not expected


def exercise(client, customer_name):
    for paid in (1, 2):
        number = f'SPLIT-{paid}-1'
        lines = [item(paid, False), item(1, True)]
        status, receipt = client.post('/v1/openapi/sale/contract/add', dict(
            HTId=number, Title=number, CompanyId=7, CompanyName=customer_name, contractList=lines))
        assert status == 200 and receipt['Code'] == 200
        ord_value = receipt['Data']['Ord']
        assert type(ord_value) is int and ord_value > 0
        status, detail = client.post('/v1/openapi/sales/contract/detail', {'ord': ord_value})
        assert status == 200 and detail['Code'] == 200
        data = detail['Data']
        assert data['ord'] == ord_value and data['Htid'] == number and data['CompanyId'] == 7
        assert Decimal(data['Money1']) == paid * 90
        rows = data['contractlist']
        assert matches(lines, rows, ord_value) and matches(lines, rows[::-1], ord_value)
        sale, gift = sorted(rows, key=lambda row: row['IsGift'] == '是')
        wrong_total = {FIELDS[-1]: '2'}
        assert not matches([lines[0], dict(lines[1], **wrong_total)],
                           [sale, dict(gift, **wrong_total)], ord_value)
        for flag in (None, False):
            changed_line, changed_row = lines[1].copy(), gift.copy()
            if flag is None:
                del changed_line['IsGift'], changed_row['IsGift']
            else:
                changed_line['IsGift'], changed_row['IsGift'] = False, '否'
            assert not matches(lines, [sale, changed_row], ord_value)
            assert not matches([lines[0], changed_line], [sale, changed_row], ord_value)
        second = dict(sale, Id=gift['Id'])
        discounts = [lines[0], dict(lines[0], Concessions=5)]
        assert matches(discounts, [dict(second, concessions='5'), sale], ord_value)
        assert not matches(discounts, [dict(second, concessions='6'), sale], ord_value)
        policy = {FIELDS[1]: '另一合成政策'}
        assert not matches([lines[0], dict(lines[0], **policy)], [sale, dict(second, **policy)], ord_value)
        assert not matches(lines, [dict(rows[0], num1=paid + 1)], ord_value)
        assert not matches(lines, [rows[0], dict(rows[1], Id=rows[0]['Id'])], ord_value)
        assert not matches([lines[0]] * 2, [rows[0], dict(rows[0], Id=rows[1]['Id'])], ord_value)
        for index in range(2):
            for key in FIELDS:
                changed = [dict(row) for row in rows]
                del changed[index][key]
                assert not matches(lines, changed, ord_value)
            for key in ('IsGift', 'priceAfterTax', FIELDS[0]):
                changed = [dict(row) for row in rows]
                changed[index][key] = rows[1 - index][key]
                assert not matches(lines, changed, ord_value)

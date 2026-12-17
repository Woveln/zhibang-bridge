"""仅用于隔离回环的同品拆赠回读。"""

from decimal import Decimal


FIELDS = tuple('sysIcusIInheritIdIidI' + suffix for suffix in ('4102', '4089', '4023', '4090', '4091'))


def item(quantity, gift):
    values = ('赠送' if gift else '促销', '合成政策', '模拟物流', '1', '2')
    return dict(ProductName='模拟商品1', ProductCode='P001', productUnitName='箱',
                Num=quantity, Price=0 if gift else 90, Discount=1, Concessions=0,
                InvoiceTypeName='模拟票据', IsGift=gift, **dict(zip(FIELDS, values)))


def matches(request, rows, ord_value):
    expected = {}
    ids = set()
    for line in request:
        signature = (line['ProductCode'], line['productUnitName'], line['Num'], line['Price'],
                     str(line['Concessions']), '是' if line['IsGift'] else '否')
        if signature in expected:
            return False
        expected[signature] = line
    for row in rows:
        ident = row.get('Id')
        if (type(ident) is not int or ident <= 0 or ident in ids or row.get('Ord') != ord_value
                or type(row.get('num1')) is not int or type(row.get('priceAfterTax')) is not int):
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

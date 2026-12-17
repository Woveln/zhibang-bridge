use super::*;

fn native() -> Value {
    json!({"Code":200,"Data":{
        "Htid":"SAMPLE-A", "SpStatus":"待审批", "CurSp":"模拟审批人",
        "FkDays":"0", "Intro2":"<p>样例</p>", "Changelist":[{"ID":1}],
        "addresslist":[{"addressId":"731","receiver":"样例","mobile":"001",
        "phone":"002","AllAddress":"示例地区示例路","zip":"000003","DeliveryRemark":"样例备注","Areaid":"42"}],
        "contractlist":[{"Id":11,"sysIcusIInheritIdIidI4023":"模拟物流",
        "sysIcusIInheritIdIidI4091":0,"sysIcusIInheritIdIidI4093":"0","sysIcusIInheritIdIidI4103":"",
        "sysIcusIInheritIdIidI4955":null,"alternate4962":"0"},{"Id":12}]
    }})
}

fn observe(doc: &Value, baseline: Option<&str>) -> Result<Value> {
    let request = Request {
        expected_number: "SAMPLE-A".into(),
        expected_non_address_digest: baseline.map(str::to_owned),
        expected_contract_version: None,
    };
    parse(&serde_json::to_vec(doc)?, 48, &request, baseline.is_none())
}

#[test]
fn company_name_is_not_a_key_and_numeric_conflicts_fail() {
    let mut doc = native();
    doc["Data"]["Company"] = json!("样例客户");
    assert!(observe(&doc, None).unwrap()["reported_customer_id"].is_null());
    doc["Data"]["CompanyId"] = json!(7);
    assert_eq!(observe(&doc, None).unwrap()["reported_customer_id"], 7);
    for value in [json!(8), json!("8"), json!("07")] {
        doc["Data"]["Company"] = value;
        assert!(observe(&doc, None).is_err());
    }
}

#[test]
fn error_envelopes_never_produce_a_digest_or_match() {
    let mut request: Request =
        serde_json::from_value(json!({"expected_number":"SAMPLE-A"})).unwrap();
    let mut doc = native();
    doc["Msg"] = json!("OK");
    let baseline = parse(doc.to_string().as_bytes(), 48, &request, false).unwrap();
    for digest in [
        None,
        Some(baseline["non_address_digest"].as_str().unwrap().to_owned()),
    ] {
        request.expected_non_address_digest = digest;
        assert!(parse(doc.to_string().as_bytes(), 48, &request, false).is_ok());
        for (key, value) in [
            ("SystemErrorSign", json!(true)),
            ("Msg", json!("无权限")),
            ("Msg", json!({"error":true})),
            ("Msg", json!(null)),
            ("Msg", json!(false)),
            ("msg", json!("失败")),
            ("Code ", json!(400)),
            ("data", json!({})),
            ("success", json!(false)),
            ("Error", json!("失败")),
        ] {
            let mut bad = doc.clone();
            bad[key] = value;
            assert!(parse(bad.to_string().as_bytes(), 48, &request, false).is_err());
        }
    }
}

#[test]
fn raw_detail_rejects_duplicate_keys_and_retains_decimal_precision() {
    let request = Request {
        expected_number: "SAMPLE-A".into(),
        expected_non_address_digest: None,
        expected_contract_version: None,
    };
    let raw = native().to_string();
    for (key, duplicate) in [
        (r#""SpStatus":"#, r#""Sp\u0053tatus":"已审批","SpStatus":"#),
        (
            r#""sysIcusIInheritIdIidI4091":"#,
            r#""sysIcusIInheritIdIidI4091":1,"sysIcusIInheritIdIidI4091":"#,
        ),
    ] {
        assert!(parse(raw.replace(key, duplicate).as_bytes(), 48, &request, true).is_err());
    }
    let digest = |amount: &str| {
        let body = raw.replace(r#""Id":11"#, &format!(r#""Id":11,"amount":{amount}"#));
        parse(body.as_bytes(), 48, &request, true).unwrap()["non_address_digest"].clone()
    };
    assert_ne!(digest("1.00000000000000001"), digest("1.00000000000000002"));
}

#[test]
fn production_retains_unknown_fields_and_simulator_checks_commit() {
    let mut doc = native();
    let mut request: Request =
        serde_json::from_value(json!({"expected_number":"SAMPLE-A"})).unwrap();
    let baseline = parse(doc.to_string().as_bytes(), 48, &request, false).unwrap();
    request.expected_non_address_digest =
        Some(baseline["non_address_digest"].as_str().unwrap().into());
    doc["Data"]["contract_version"] = json!("later");
    assert_eq!(
        parse(doc.to_string().as_bytes(), 48, &request, false).unwrap()["non_address_matches"],
        false
    );
    request.expected_contract_version = Some("committed".into());
    assert!(parse(doc.to_string().as_bytes(), 48, &request, true).is_err());
    doc["Data"]["contract_version"] = json!("committed");
    doc["Data"]["contractlist"][1]["Price"] = json!("12");
    assert_eq!(
        parse(doc.to_string().as_bytes(), 48, &request, true).unwrap()["non_address_matches"],
        false
    );
}

#[test]
fn unicode_aliases_and_approval_fields_are_observational_only() {
    let mut doc = native();
    doc["Data"]["contractlist"][0]["别名-4091"] = json!("0");
    let report = observe(&doc, None).unwrap();
    assert_eq!(
        report["field_types"]["lines"][0]["fields"]["4091"]["other_suffix_keys"]["别名-4091"],
        "string_zero"
    );
    doc["Data"]["SpStatus"] = json!("待审批 ");
    doc["Data"]["CurSp"] = Value::Null;
    let report = observe(&doc, None).unwrap();
    assert_eq!(report["approval_status"], "待审批 ");
    assert!(report["current_approver"].is_null());

    let mut absent = native();
    absent["Data"].as_object_mut().unwrap().remove("SpStatus");
    absent["Data"].as_object_mut().unwrap().remove("CurSp");
    let report = observe(&absent, None).unwrap();
    assert!(report["approval_status"].is_null());
    assert!(report["current_approver"].is_null());
}

#[test]
fn raw_object_row_and_diagnostics_preserve_absence_and_types() {
    let report = observe(&native(), None).unwrap();
    assert_eq!(
        report["shipping_address"],
        json!({"source_key":"731","area_key":"42","recipient":"样例","mobile":"001","phone":"002","address":"示例地区示例路","postal_code":"000003","delivery_remark":"样例备注"})
    );
    assert_eq!(report["approval_status"], "待审批");
    assert_eq!(report["current_approver"], "模拟审批人");
    for key in [
        "reported_ord",
        "reported_customer_id",
        "non_address_matches",
    ] {
        assert!(report[key].is_null());
    }
    assert_eq!(report["ownership_verified"], false);
    assert_eq!(report["write_allowed"], false);
    let lines = &report["field_types"]["lines"];
    assert_eq!(lines[0]["logistics_company"], "模拟物流");
    assert_eq!(lines[1]["fields"]["4023"]["exact"], "missing");
    for (suffix, expected) in [
        ("4091", "integer_zero"),
        ("4093", "string_zero"),
        ("4103", "empty_string"),
        ("4955", "null"),
        ("4962", "missing"),
    ] {
        assert_eq!(lines[0]["fields"][suffix]["exact"], expected);
    }
    assert_eq!(
        lines[0]["fields"]["4962"]["other_suffix_keys"]["alternate4962"],
        "string_zero"
    );
}

#[test]
fn address_alone_cannot_reconcile_bill_changes() {
    let doc = native();
    let first = observe(&doc, None).unwrap();
    let baseline = first["non_address_digest"].as_str();
    let mut empty = doc.clone();
    empty["Data"]["addresslist"] = json!([]);
    let blank = observe(&empty, baseline).unwrap();
    assert_eq!(blank["non_address_matches"], true);
    assert!(blank["shipping_address"].is_null());
    for (path, v) in [
        ("/Data/FkDays", json!(0)),
        ("/Data/SpStatus", json!("无需审批")),
        ("/Data/CurSp", json!("其他")),
        ("/Data/Changelist", json!([])),
        ("/Data/Intro2", json!("样例")),
        (
            "/Data/contractlist/1",
            json!({"Id":12,"sysIcusIInheritIdIidI4962":null}),
        ),
    ] {
        let mut changed = doc.clone();
        *changed.pointer_mut(path).unwrap() = v;
        let result = observe(&changed, baseline).unwrap();
        assert_eq!(result["non_address_matches"], false, "{path}");
        assert_eq!(result["shipping_address"], first["shipping_address"]);
    }
    let data = empty["Data"].as_object_mut().unwrap();
    data.remove("FkDays");
    data.insert("fkdays".into(), json!("0"));
    let changed = observe(&empty, baseline).unwrap();
    assert_eq!(changed["field_types"]["FkDays"], "missing");
    assert_eq!(
        changed["field_types"]["day_aliases"]["fkdays"],
        "string_zero"
    );
    assert_eq!(changed["non_address_matches"], false);
}

#[test]
fn reject_ambiguous_or_incomplete_details() {
    for (k, v) in [
        ("HTId", json!("other")),
        ("Htid ", json!("other")),
        ("address", json!({"receiver":"other"})),
        ("ord", json!(49)),
        ("CompanyId", json!(false)),
        ("SpStatus", json!(false)),
        ("CurSp", json!(false)),
        ("AddressList", json!([])),
        ("contractlist", json!([])),
        ("addresslist", json!(null)),
    ] {
        let mut doc = native();
        doc["Data"][k] = v;
        assert!(observe(&doc, None).is_err(), "{k}");
    }
    let mut doc = native();
    let row = doc["Data"]["addresslist"][0].clone();
    for k in row.as_object().unwrap().keys() {
        let mut bad = doc.clone();
        bad["Data"]["addresslist"][0][k] = Value::Null;
        assert!(observe(&bad, None).is_err(), "{k}");
    }
    doc["Data"]["addresslist"][0]["addressId"] = json!("0");
    assert!(observe(&doc, None).is_err());
    doc["Data"]["addresslist"] = json!([row, row]);
    assert!(observe(&doc, None).is_err());
}

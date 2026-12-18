//! 设址需要重建整单。只接受能明确还原的值，独立于明细补写的兼容解析。
use super::*;
use anyhow::ensure;

fn name(field: &Value) -> Result<&str> {
    let key = field["dbname"].as_str().context("缺少 dbname")?;
    ensure!(
        !key.is_empty()
            && key.trim() == key
            && !key.starts_with('@')
            && !key.chars().any(char::is_control),
        "无效字段名"
    );
    Ok(key)
}

/// 拒绝原因只描述 JSON 形态；仅在真正进入拒绝路径时取值，不含字段内容。
fn value_reason(value: Option<&Value>) -> &'static str {
    match value {
        None => "absent",
        Some(Value::Null) => "null",
        Some(Value::Number(number)) if !(number.is_i64() || number.is_u64()) => "float",
        Some(Value::Object(_)) => "object",
        Some(Value::Array(_)) => "array",
        Some(_) => "unsupported",
    }
}

/// 拒绝信息只携带 dbname/uitype/reason，不携带字段值，避免上游内容进入日志。
fn reject(field: &Value, reason: &str) -> anyhow::Error {
    anyhow!(
        "字段值无法无损还原：dbname={} uitype={} reason={reason}",
        field
            .get("dbname")
            .and_then(Value::as_str)
            .unwrap_or("<missing>"),
        field
            .get("uitype")
            .and_then(Value::as_str)
            .unwrap_or("<missing>")
    )
}

fn text(field: &Value, value: Option<&Value>) -> Result<String> {
    let raw = match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => return Err(reject(field, value_reason(value))),
    };
    decode_text(field, raw)
}

fn grid_text(field: &Value, value: Option<&Value>) -> Result<String> {
    if value.is_none_or(Value::is_null) && field["uitype"].is_null() {
        return Ok(String::new());
    }
    let raw = match value {
        None | Some(Value::Null) => return Ok(String::new()),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(value)) => value.to_string(),
        _ => return Err(reject(field, value_reason(value))),
    };
    if let Some(encoded) = raw.strip_prefix("__json:") {
        let wrapped: Value =
            serde_json::from_str(encoded).map_err(|_| reject(field, "invalid-wrapper"))?;
        let Some(object) = wrapped.as_object() else {
            return Err(reject(field, "invalid-wrapper"));
        };
        if object
            .keys()
            .any(|key| !matches!(key.as_str(), "fieldvalue" | "source"))
        {
            return Err(reject(field, "unknown-wrapper-key"));
        }
        let Some(source) = object.get("source").and_then(Value::as_object) else {
            return Err(reject(field, "missing-wrapper-source"));
        };
        if source.get("options").and_then(Value::as_array).is_none() {
            return Err(reject(field, "missing-wrapper-options"));
        }
        if object.get("fieldvalue").is_some_and(|value| {
            !matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
        }) {
            return Err(reject(field, "invalid-wrapper-fieldvalue"));
        }
    }
    decode_text(field, raw)
}

fn decode_text(field: &Value, raw: String) -> Result<String> {
    let result = if let Some(encoded) = raw.strip_prefix("__json:") {
        let cell: Value =
            serde_json::from_str(encoded).map_err(|_| reject(field, "invalid-wrapper"))?;
        contracts::json_field_value(&cell)
    } else {
        raw
    };
    if result.contains(['\x01', '\x02', '\x03', '\x04', '\0']) {
        return Err(reject(field, "control-char"));
    }
    Ok(result)
}

/// 浏览器 `Bill.getBillData` 对叶控件的取值规则（生产 Modify 页只读实测，Ord=132，
/// 未写入；已在真实 Modify DOM 直接运行 `Bill.getBillData` 核对）：普通
/// `textbox`/`hiddenbox`/`intbox`/`editorbox` 缺 `value` 时 DOM 控件 `value=""`、
/// 按空串提交，`defvalue` 是布局默认值、不能代替 `value`；`textlabel` 提交的是
/// 渲染后的 `label.innerHTML`，其初始化来源是 `defvalue`（实测 slectBzHl 的
/// PageInitParams `value` 与实际提交值不同，`value` 不参与提交），仅**非空**
/// `defvalue` 有实测依据；`nullspace` 是布局占位、`button` 是页面按钮，均不出现在
/// 提交里（见 `Layout::fields`）。其余形态（显式 null、未知 uitype、缺/空/null
/// `defvalue` 的 textlabel 等）没有浏览器行为证据，保持拒绝，宁可 502 也不写
/// 猜测值。
fn leaf_text(field: &Value) -> Result<String> {
    let uitype = field["uitype"].as_str();
    if uitype == Some("textlabel") {
        // innerHTML 由 defvalue 初始化；仅非空 defvalue 有实测依据（slectBzHl）。
        // 缺失、null 或空串 defvalue 都无法从 PageInitParams 确定渲染值，
        // fail closed，不在 "" 与 value 之间猜。
        match field.get("defvalue") {
            None => return Err(reject(field, "defvalue-absent")),
            Some(Value::Null) => return Err(reject(field, "defvalue-null")),
            Some(defvalue) => {
                let rendered = text(field, Some(defvalue))?;
                if rendered.is_empty() {
                    return Err(reject(field, "defvalue-empty"));
                }
                return Ok(rendered);
            }
        }
    }
    if field.get("value").is_none()
        && matches!(
            uitype,
            Some("textbox" | "hiddenbox" | "intbox" | "editorbox")
        )
    {
        return Ok(String::new());
    }
    if matches!(
        field["dbname"]
            .as_str()
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("person1" | "person2")
    ) && matches!(field.get("value"), Some(Value::String(value)) if value.trim() == "0")
    {
        return Ok(String::new());
    }
    text(field, field.get("value"))
}

#[derive(Default)]
struct Layout<'a> {
    keys: HashSet<String>,
    fields: Vec<(String, String)>,
    tables: Vec<&'a str>,
    grids: BTreeMap<&'a str, contracts::GridView<'a>>,
}

impl<'a> Layout<'a> {
    fn fields(&mut self, fields: &'a Value) -> Result<()> {
        for field in fields.as_array().context("字段列表损坏")? {
            if let Some(children) = field.get("children") {
                if !children.as_array().context("子字段列表损坏")?.is_empty() {
                    // Some pages give a group a dbname even though only its children
                    // are submitted. Treat that name as layout metadata. If the group
                    // also has a value, it is an independent form field and must be
                    // preserved alongside its children.
                    if field.get("value").is_some() {
                        let key = name(field)?;
                        ensure!(self.keys.insert(key.to_ascii_lowercase()), "表头字段重复");
                        self.fields
                            .push((format!("b_f_sv_{key}"), leaf_text(field)?));
                    }
                    self.fields(children)?;
                    continue;
                }
            }
            // nullspace 是布局占位（dbname 常以 @ 开头），button 是页面按钮控件，
            // 两者均不出现在 Bill.getBillData，重建时跳过不提交。
            if matches!(field["uitype"].as_str(), Some("nullspace" | "button")) {
                continue;
            }
            let key = name(field)?;
            ensure!(self.keys.insert(key.to_ascii_lowercase()), "表头字段重复");
            if field["uitype"] == "listview" {
                ensure!(field.get("value").is_none_or(|v| v == ""), "表格占位含值");
                self.tables.push(key);
            } else {
                self.fields
                    .push((format!("b_f_sv_{key}"), leaf_text(field)?));
            }
        }
        Ok(())
    }

    fn grids(&mut self, node: &'a Value) -> Result<()> {
        match node {
            Value::Object(obj) => {
                if obj.contains_key("headers") || obj.contains_key("rows") {
                    let id = node["id"].as_str().context("缺少表格 ID")?;
                    let grid = contracts::GridView {
                        headers: node["headers"].as_array().context("表格缺少列")?,
                        rows: node["rows"].as_array().context("表格缺少行")?,
                    };
                    ensure!(self.grids.insert(id, grid).is_none(), "表格 ID 重复");
                }
                for child in obj.values() {
                    self.grids(child)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.grids(item)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub(super) fn is_empty_person(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty() || text.trim() == "0",
        _ => false,
    }
}

// 只排除保存时间戳和唯一地址表的行。保留字段是否存在及 JSON 类型，
// 不用表单字符串比较，避免将数值 0、字符串 "0" 等视为相同。
pub(super) fn baseline(root: &Value) -> Result<Value> {
    fn normalize_person_sentinel(node: &mut Value) {
        match node {
            Value::Object(object) => {
                let key = object
                    .get("dbname")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if matches!(key.as_str(), "person1" | "person2")
                    && object.get("value").is_some_and(is_empty_person)
                {
                    object.remove("value");
                }
                for value in object.values_mut() {
                    normalize_person_sentinel(value);
                }
            }
            Value::Array(values) => {
                for value in values {
                    normalize_person_sentinel(value);
                }
            }
            _ => {}
        }
    }
    fn clear_rows(node: &mut Value) -> usize {
        match node {
            Value::Object(obj) => {
                let grid = obj.get("id").is_some_and(|id| id == ADDRESS_LIST_ID)
                    && obj.get("headers").is_some_and(Value::is_array)
                    && obj.get("rows").is_some_and(Value::is_array);
                let nested: usize = obj.values_mut().map(clear_rows).sum();
                if grid {
                    obj.remove("rows");
                }
                nested + usize::from(grid)
            }
            Value::Array(items) => items.iter_mut().map(clear_rows).sum(),
            _ => 0,
        }
    }
    let mut page = root.clone();
    normalize_person_sentinel(&mut page);
    ensure!(clear_rows(&mut page) == 1, "地址表不唯一");
    page.as_object_mut()
        .context("页面根节点损坏")?
        .remove("savetimestamp");
    Ok(page)
}

pub(super) fn unchanged(before: &Value, after: &Value) -> bool {
    matches!((baseline(before), baseline(after)), (Ok(a), Ok(b)) if a == b)
}

pub(super) fn digest(
    context: &ContractContext,
    target: &ShippingSnapshot,
    version: &str,
) -> Result<[u8; 32]> {
    ensure!(!version.trim().is_empty(), "缺少提交版本");
    // 模拟器专属域标签：与正式写待核摘要（目标地址绑定）域分离，互不混淆。
    let bytes = serde_json::to_vec(&(
        "simulator-shipping-pending-v1",
        context.customer_id,
        baseline(&context.page.root)?,
        target,
        version,
    ))?;
    Ok(Sha256::digest(bytes).into())
}

pub(super) fn form(
    root: &Value,
    info: &ContractAddressInfo,
    desired: &ShippingSnapshot,
    formal_source: Option<&ShippingSource>,
) -> Result<Vec<(String, String)>> {
    let mut layout = Layout::default();
    for group in root["groups"].as_array().context("缺少表头")? {
        layout.fields(&group["fields"])?;
    }
    layout.grids(root)?;
    ensure!(
        layout.tables.contains(&ADDRESS_LIST_ID)
            && layout.tables.contains(&contracts::CONTRACT_LIST),
        "缺少地址或明细声明"
    );
    for id in layout.tables {
        let grid = layout.grids.remove(id).context("声明的表格缺失")?;
        let mut names = HashSet::new();
        ensure!(!grid.headers.is_empty(), "空表头");
        for header in grid.headers {
            let key = header["dbname"].as_str().context("缺少 dbname")?;
            // 这两种 UI 列占据行宽，但不参与保存；仍检查它们的重复键。
            let readonly_ui = matches!(
                (key, header["uitype"].as_str()),
                ("@indexcol", Some("lvwindexcol")) | ("@allselectcol", Some("lvwallselectcol"))
            ) && header.get("cansave") != Some(&Value::Bool(true));
            if !readonly_ui {
                name(header)?;
            }
            ensure!(names.insert(key.to_ascii_lowercase()), "列重复");
        }
        let columns = contracts::save_columns(grid);
        ensure!(!columns.is_empty(), "没有可保存列");
        let positions: Vec<usize> = columns.iter().map(|(_, index)| *index).collect();
        let position_by_dbname: BTreeMap<&str, usize> = columns
            .iter()
            .enumerate()
            .map(|(position, (dbname, _))| (dbname.as_str(), position))
            .collect();
        let mut rows = Vec::new();
        for row in grid.rows {
            let cells = row.as_array().context("表格行损坏")?;
            ensure!(cells.len() == grid.headers.len(), "行宽与列数不符");
            let mut values = Vec::with_capacity(columns.len());
            for index in &positions {
                let header = &grid.headers[*index];
                // Persisted formal address rows may contain a receiver linkbox with
                // display-only links. The browser submits its hidden fieldvalue,
                // which is empty after selecting an address. The formal source below
                // supplies the authoritative address reference and snapshot checks.
                if id == ADDRESS_LIST_ID
                    && formal_source.is_some()
                    && header["dbname"] == "receiver"
                {
                    values.push(String::new());
                } else {
                    values.push(if id == contracts::CONTRACT_LIST {
                        grid_text(header, cells.get(*index))?
                    } else {
                        text(header, cells.get(*index))?
                    });
                }
            }
            rows.push(values);
        }
        ensure!(
            id != contracts::CONTRACT_LIST || !rows.is_empty(),
            "合同明细为空"
        );
        ensure!(
            !rows.iter().any(|row| row.len() == 1 && row[0].is_empty()),
            "单列空行无法与空表区分"
        );
        if id == ADDRESS_LIST_ID {
            if rows.is_empty() {
                rows.push(vec![String::new(); columns.len()]);
            }
            ensure!(rows.len() == 1, "地址行不唯一");
            if let Some(source) = formal_source {
                let raw_id = source.raw_id.as_str();
                ensure!(!raw_id.is_empty(), "来源地址主键为空");
                let area_id = source.area_id.as_deref().context("来源地址缺少地区主键")?;
                // 来源收件人姓名仍是必要条件：写后回读按地址引用确认时，服务端按
                // addressId 派生的快照必须与来源快照逐字段相等（含收件人），
                // formal_pending_digest 也绑定它；但姓名不进入提交序列化。
                source
                    .snapshot
                    .recipient
                    .as_deref()
                    .context("来源地址缺少收件人姓名")?;
                // 真实浏览器形态（2026-12-18 ego-browser 实测，选址保存后只读运行
                // Bill.getBillData）：receiver 单元格提交的是 linkbox 隐藏 input 的
                // fieldvalue，选址后为空串——显示名只存在于 links[0].title 与显示
                // input，不参与提交；服务端按 addressId 派生收件人。正式路径提交
                // 空串 receiver 与真实地址 Areaid，不得把显示名写进表单。
                for (dbname, value) in [
                    ("addressId", raw_id),
                    ("receiver", ""),
                    ("Areaid", area_id),
                    (
                        "mobile",
                        source.snapshot.mobile.as_deref().unwrap_or_default(),
                    ),
                    (
                        "phone",
                        source.snapshot.phone.as_deref().unwrap_or_default(),
                    ),
                    (
                        "AllAddress",
                        source.snapshot.address.as_deref().unwrap_or_default(),
                    ),
                    (
                        "zip",
                        source.snapshot.postal_code.as_deref().unwrap_or_default(),
                    ),
                    (
                        "DeliveryRemark",
                        source.remark.as_deref().unwrap_or_default(),
                    ),
                ] {
                    let Some(position) = position_by_dbname.get(dbname).copied() else {
                        continue;
                    };
                    ensure!(
                        !value.contains(['\x01', '\x02', '\x03', '\x04', '\0'])
                            && !value.starts_with("__json:"),
                        "地址值无法安全编码"
                    );
                    rows[0][position] = value.to_owned();
                }
            } else {
                for (column, value) in [
                    (&info.columns.recipient, &desired.recipient),
                    (&info.columns.mobile, &desired.mobile),
                    (&info.columns.phone, &desired.phone),
                    (&info.columns.address, &desired.address),
                    (&info.columns.postal_code, &desired.postal_code),
                ] {
                    let position = position_by_dbname
                        .get(column.dbname.as_str())
                        .copied()
                        .context("地址快照列不可保存")?;
                    ensure!(columns[position].0 == column.dbname, "地址列不一致");
                    let value = value.as_deref().unwrap_or_default();
                    ensure!(
                        !value.contains(['\x01', '\x02', '\x03', '\x04', '\0'])
                            && !value.starts_with("__json:"),
                        "地址值无法安全编码"
                    );
                    rows[0][position] = value.to_owned();
                }
            }
        }
        layout.fields.push((
            format!("b_f_sv_{id}"),
            contracts::table_text(&columns, &rows),
        ));
    }
    ensure!(layout.grids.is_empty(), "存在未声明表格");
    Ok(layout.fields)
}

#[cfg(test)]
mod browser_value_tests {
    use super::*;
    use serde_json::json;

    fn page_with_ui_headers() -> Value {
        // 按合同明细实际 UI 表头形态构造，全部业务值为合成数据。
        json!({
            "groups": [{"fields": [
                {"dbname": "addresslist", "uitype": "listview", "value": ""},
                {"dbname": "contractlist", "uitype": "listview", "value": ""},
                {"dbname": "remark", "value": "keep"}
            ]}],
            "grids": [
                {"id": "addresslist", "headers": [
                    {"dbname": "receiver", "cansave": true},
                    {"dbname": "mobile", "cansave": true},
                    {"dbname": "phone", "cansave": true},
                    {"dbname": "AllAddress", "cansave": true},
                    {"dbname": "zip", "cansave": true}
                ], "rows": []},
                {"id": "contractlist", "headers": [
                    {"dbname": "@indexcol", "uitype": "lvwindexcol", "cansave": false},
                    {"dbname": "id", "cansave": true},
                    {"dbname": "@allselectcol", "uitype": "lvwallselectcol"},
                    {"dbname": "num1", "cansave": true}
                ], "rows": [[1, "64", false, "2"]]}
            ]
        })
    }

    fn form_for_page(root: &Value) -> Result<Vec<(String, String)>> {
        let info = parse_contract_address_info(root)?;
        let desired = ShippingSnapshot {
            recipient: Some("收件人".into()),
            mobile: None,
            phone: None,
            address: None,
            postal_code: None,
        };
        form(root, &info, &desired, None)
    }

    #[test]
    fn form_skips_known_readonly_ui_headers_and_preserves_save_column_positions() {
        let form = form_for_page(&page_with_ui_headers()).unwrap();
        assert_eq!(
            form,
            vec![
                ("b_f_sv_remark".into(), "keep".into()),
                (
                    "b_f_sv_addresslist".into(),
                    "receiver\u{1}\u{3}mobile\u{1}\u{3}phone\u{1}\u{3}AllAddress\u{1}\u{3}zip\u{2}\u{4}收件人\u{1}\u{3}\u{1}\u{3}\u{1}\u{3}\u{1}\u{3}".into()
                ),
                (
                    "b_f_sv_contractlist".into(),
                    "id\u{1}\u{3}num1\u{2}\u{4}64\u{1}\u{3}2".into()
                )
            ]
        );
    }

    #[test]
    fn form_rejects_unknown_mismatched_and_saveable_ui_headers() {
        for header in [
            json!({"dbname": "@unknown", "uitype": "lvwindexcol", "cansave": false}),
            json!({"dbname": "@indexcol", "uitype": "lvwallselectcol", "cansave": false}),
            json!({"dbname": "@allselectcol", "uitype": "lvwindexcol", "cansave": false}),
            json!({"dbname": "@indexcol", "cansave": false}),
            json!({"dbname": "@allselectcol", "uitype": "unknown", "cansave": false}),
            json!({"dbname": "@indexcol", "uitype": "lvwindexcol", "cansave": true}),
            json!({"dbname": "@allselectcol", "uitype": "lvwallselectcol", "cansave": true}),
        ] {
            let mut root = page_with_ui_headers();
            root["grids"][1]["headers"][0] = header.clone();
            assert_eq!(
                form_for_page(&root).unwrap_err().to_string(),
                "无效字段名",
                "{header}"
            );
        }
    }

    #[test]
    fn form_with_ui_headers_still_rejects_row_width_mismatch() {
        let mut root = page_with_ui_headers();
        root["grids"][1]["rows"][0].as_array_mut().unwrap().pop();
        assert_eq!(
            form_for_page(&root).unwrap_err().to_string(),
            "行宽与列数不符"
        );
    }

    #[test]
    fn form_with_ui_headers_still_rejects_duplicate_keys() {
        for (index, header) in [
            (2, json!({"dbname": "@indexcol", "uitype": "lvwindexcol"})),
            (3, json!({"dbname": "ID", "cansave": true})),
        ] {
            let mut root = page_with_ui_headers();
            root["grids"][1]["headers"][index] = header;
            assert_eq!(form_for_page(&root).unwrap_err().to_string(), "列重复");
        }
    }

    #[test]
    fn form_with_ui_headers_still_requires_save_columns() {
        let mut root = page_with_ui_headers();
        for header in root["grids"][1]["headers"].as_array_mut().unwrap() {
            header["cansave"] = json!(false);
        }
        assert_eq!(
            form_for_page(&root).unwrap_err().to_string(),
            "没有可保存列"
        );
    }

    #[test]
    fn baseline_normalizes_person_blank_forms_without_sentinel_collisions() {
        let mut missing = page_with_ui_headers();
        missing["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"person1"}));
        for value in [
            json!(null),
            json!(""),
            json!(" \t"),
            json!("0"),
            json!(" 0 "),
        ] {
            let mut page = missing.clone();
            page["groups"][0]["fields"][3]["value"] = value;
            assert_eq!(baseline(&page).unwrap(), baseline(&missing).unwrap());
        }
        let mut ordinary = missing.clone();
        ordinary["groups"][0]["fields"][3]["value"] = json!("s:");
        assert_ne!(baseline(&ordinary).unwrap(), baseline(&missing).unwrap());
        let mut numeric_zero = missing.clone();
        numeric_zero["groups"][0]["fields"][3]["value"] = json!(0);
        assert_ne!(
            baseline(&numeric_zero).unwrap(),
            baseline(&missing).unwrap()
        );
    }

    #[test]
    fn baseline_keeps_person_empty_rules_scoped_to_person_fields() {
        let mut missing = page_with_ui_headers();
        missing["groups"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(json!({"dbname":"other"}));
        let mut blank = missing.clone();
        blank["groups"][0]["fields"][3]["value"] = json!(" ");
        assert_ne!(baseline(&blank).unwrap(), baseline(&missing).unwrap());
    }

    #[test]
    fn text_uses_contract_cell_serialization_for_null_float_and_wrappers() {
        for (field, value, expected) in [
            (
                json!({"dbname":"unit"}),
                json!("__json:{\"fieldvalue\":\"BOX\",\"source\":{\"options\":[{\"v\":\"BOX\"}]}}"),
                "BOX",
            ),
            (
                json!({"dbname":"unit"}),
                json!("__json:{\"fieldvalue\":\"\",\"source\":{\"options\":[{\"v\":\"BOX\"}]}}"),
                "BOX",
            ),
        ] {
            assert_eq!(text(&field, Some(&value)).unwrap(), expected);
        }
        assert_eq!(
            grid_text(&json!({"dbname":"quantity"}), Some(&json!(2.125))).unwrap(),
            "2.125"
        );
        assert_eq!(
            grid_text(&json!({"dbname":"optional"}), Some(&Value::Null)).unwrap(),
            ""
        );
    }

    #[test]
    fn contract_grid_preserves_null_float_and_wrapped_saved_cells() {
        let mut root = page_with_ui_headers();
        root["grids"][1]["headers"] = json!([
            {"dbname":"@indexcol", "uitype":"lvwindexcol"},
            {"dbname":"id", "cansave":true},
            {"dbname":"structCode", "cansave":true},
            {"dbname":"num1", "cansave":true},
            {"dbname":"unit", "cansave":true}
        ]);
        root["grids"][1]["rows"] = json!([[
            0,
            "64",
            null,
            2.125,
            "__json:{\"fieldvalue\":\"BOX\",\"source\":{\"options\":[{\"v\":\"BOX\"}]}}"
        ]]);
        let form = form_for_page(&root).unwrap();
        let encoded = &form
            .iter()
            .find(|(key, _)| key == "b_f_sv_contractlist")
            .unwrap()
            .1;
        assert_eq!(encoded, "id\u{1}\u{3}structCode\u{1}\u{3}num1\u{1}\u{3}unit\u{2}\u{4}64\u{1}\u{3}\u{1}\u{3}2.125\u{1}\u{3}BOX");
    }

    /// 生产 Modify 页（Ord=132）只读实测的 Bill.getBillData 取值规则
    /// （已在真实 DOM 直接运行核对，未写入）。
    #[test]
    fn browser_value_rules_for_leaf_controls() {
        // 普通输入控件缺 value：浏览器按 DOM 空值提交 ""，defvalue 不代替 value。
        for kind in ["textbox", "hiddenbox", "intbox", "editorbox"] {
            let field = json!({"dbname": "example", "uitype": kind, "defvalue": "metadata"});
            assert_eq!(leaf_text(&field).unwrap(), "", "{kind}");
        }
        // textlabel 提交渲染后的 label.innerHTML，初始化来源是 defvalue；
        // 实测 slectBzHl 的 PageInitParams value="0" 与实际提交值不同、
        // 不参与提交（提交 "0.5"）。
        assert_eq!(
            leaf_text(&json!({"dbname": "slectBzHl", "uitype": "textlabel", "value": "0", "defvalue": "0.5"}))
                .unwrap(),
            "0.5"
        );
        assert_eq!(
            leaf_text(
                &json!({"dbname": "label", "uitype": "textlabel", "defvalue": "display text"})
            )
            .unwrap(),
            "display text"
        );
        // 没有（或空/null）defvalue 的 textlabel 无法确定 innerHTML：拒绝，
        // 不猜 ""、不用 value。仅非空 defvalue 有实测依据。
        let no_defvalue =
            leaf_text(&json!({"dbname": "label", "uitype": "textlabel", "value": "kept"}))
                .unwrap_err();
        assert!(format!("{no_defvalue}").contains("reason=defvalue-absent"));
        let null_defvalue = leaf_text(&json!({
            "dbname": "label",
            "uitype": "textlabel",
            "value": "kept",
            "defvalue": null
        }))
        .unwrap_err();
        assert!(format!("{null_defvalue}").contains("reason=defvalue-null"));
        let empty_defvalue =
            leaf_text(&json!({"dbname": "label", "uitype": "textlabel", "defvalue": ""}))
                .unwrap_err();
        assert!(format!("{empty_defvalue}").contains("reason=defvalue-empty"));
    }

    #[test]
    fn browser_value_boundaries_stay_strict() {
        // 没有证据的形态全部拒绝：显式 null、未知/缺失 uitype、缺 value 且
        // 无 defvalue 的 textlabel、对象 defvalue、浮点值、控制符。
        for (field, reason) in [
            (
                json!({"dbname": "bz", "uitype": "textbox", "value": null}),
                "null",
            ),
            (json!({"dbname": "bz", "uitype": "unknown"}), "absent"),
            (json!({"dbname": "bz"}), "absent"),
            (
                json!({"dbname": "label", "uitype": "textlabel", "value": "kept"}),
                "defvalue-absent",
            ),
            (
                json!({"dbname": "label", "uitype": "textlabel"}),
                "defvalue-absent",
            ),
            (
                json!({"dbname": "label", "uitype": "textlabel", "defvalue": null}),
                "defvalue-null",
            ),
            (
                json!({"dbname": "label", "uitype": "textlabel", "defvalue": ""}),
                "defvalue-empty",
            ),
            (
                json!({"dbname": "label", "uitype": "textlabel", "defvalue": {"fieldvalue": "x"}}),
                "object",
            ),
            (
                json!({"dbname": "bz", "uitype": "textbox", "value": 0.5}),
                "float",
            ),
            (
                json!({"dbname": "label", "uitype": "textlabel", "defvalue": "a\u{1}b"}),
                "control-char",
            ),
        ] {
            let err = leaf_text(&field).unwrap_err();
            let message = format!("{err}");
            assert!(message.contains("字段值无法无损还原"), "{message}");
            assert!(
                message.contains(&format!("reason={reason}")),
                "{message} 期望 reason={reason}"
            );
        }
        // 拒绝信息只含 dbname/uitype/reason，不泄漏字段值。
        let err = leaf_text(&json!({
            "dbname": "rebate",
            "uitype": "unknown",
            "value": {"private": "SECRET"}
        }))
        .unwrap_err();
        let message = format!("{err}");
        assert!(!message.contains("SECRET"), "{message}");
        assert!(message.contains("dbname=rebate"), "{message}");
        assert!(message.contains("uitype=unknown"), "{message}");
    }

    #[test]
    fn nullspace_layout_placeholders_are_never_submitted() {
        let fields = json!([
            {"dbname": "@field_i__1", "uitype": "nullspace"},
            {"dbname": "btnSave", "uitype": "button", "defvalue": "保存"},
            {"dbname": "kept", "uitype": "textbox", "value": "v"}
        ]);
        let mut layout = Layout::default();
        layout.fields(&fields).unwrap();
        assert_eq!(
            layout.fields,
            vec![("b_f_sv_kept".to_string(), "v".to_string())]
        );
    }
}

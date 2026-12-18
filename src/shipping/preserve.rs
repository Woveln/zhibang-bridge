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

fn text(value: &Value) -> Result<String> {
    let raw = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => bail!("缺失或无法无损还原的值"),
    };
    let result = if let Some(encoded) = raw.strip_prefix("__json:") {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Cell {
            fieldvalue: String,
            #[serde(default)]
            links: Vec<Value>,
        }
        let cell: Cell = serde_json::from_str(encoded).map_err(|_| anyhow!("无法确认包装值"))?;
        ensure!(
            cell.links.is_empty() && !cell.fieldvalue.starts_with("__json:"),
            "无法保留关联值"
        );
        cell.fieldvalue
    } else {
        raw
    };
    ensure!(
        !result.contains(['\x01', '\x02', '\x03', '\x04', '\0']),
        "字段含表格控制符"
    );
    Ok(result)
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
                            .push((format!("b_f_sv_{key}"), text(&field["value"])?));
                    }
                    self.fields(children)?;
                    continue;
                }
            }
            let key = name(field)?;
            ensure!(self.keys.insert(key.to_ascii_lowercase()), "表头字段重复");
            if field["uitype"] == "listview" {
                ensure!(field.get("value").is_none_or(|v| v == ""), "表格占位含值");
                self.tables.push(key);
            } else {
                self.fields
                    .push((format!("b_f_sv_{key}"), text(&field["value"])?));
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

// 只排除保存时间戳和唯一地址表的行。保留字段是否存在及 JSON 类型，
// 不用表单字符串比较，避免将数值 0、字符串 "0" 等视为相同。
pub(super) fn baseline(root: &Value) -> Result<Value> {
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
            ensure!(names.insert(name(header)?.to_ascii_lowercase()), "列重复");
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
                // Formal address pages persist receiver as a linkbox wrapper whose
                // links contain the display name. The browser submits the hidden
                // fieldvalue (empty after selecting an address); display links are
                // not form values. Keep every other field fail-closed.
                if id == ADDRESS_LIST_ID
                    && formal_source.is_some()
                    && header["dbname"] == "receiver"
                {
                    values.push(String::new());
                } else {
                    values.push(text(&cells[*index])?);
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
                let _recipient = source
                    .snapshot
                    .recipient
                    .as_deref()
                    .context("来源地址缺少收件人姓名")?;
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

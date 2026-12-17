use super::*;
use crate::contracts::{RowUpdate, BUSINESS_TYPE_DBNAME};
use crate::routes::{AppState, DetailRowRequest};
use axum::{body::Bytes, http::Method};
use std::collections::BTreeSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub request_id: String,
    customer_id: u64,
    expected_number: String,
    expected_contract_version: String,
    expected_non_address_digest: String,
    rows: Vec<Row>,
    shipping_selection: Option<Selection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    row_id: i64,
    business_type: Option<String>,
    #[serde(default)]
    fields: BTreeMap<String, String>,
    expected_fields: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    address_id: String,
    expected_address_version: String,
}

pub(crate) struct Plan {
    pub form: Vec<(String, String)>,
    pub version: String,
    detail: Value,
    address: Option<ShippingSnapshot>,
    page: Value,
}

fn mismatch() -> ApiError {
    conflict("state_conflict", "合同、审批、明细原值或版本不符")
}

async fn read(
    state: &AppState,
    ord: u64,
    number: &str,
    version: &str,
) -> ApiResult<(Value, Value)> {
    let response = state
        .upstream
        .openapi(
            Method::POST,
            "/webapi/v3/sales/contract/detail",
            Some(Bytes::from(json!({"ord":ord}).to_string())),
            None,
            None,
        )
        .await
        .map_err(|_| upstream_err("无法读取补全详情"))?;
    if response.status != 200 {
        return Err(upstream_err("补全详情响应异常"));
    }
    let request = serde_json::from_value(
        json!({"expected_number":number,"expected_contract_version":version}),
    )
    .map_err(|_| mismatch())?;
    let report = observation::parse(&response.body, ord, &request, true).map_err(|_| mismatch())?;
    let mut data = observation::detail_data(&response.body).map_err(|_| mismatch())?;
    if report["reported_ord"] != ord {
        return Err(mismatch());
    }
    let fields = data.as_object_mut().ok_or_else(mismatch)?;
    for key in ["address", "addresslist", "contract_version"] {
        fields.remove(key);
    }
    Ok((data, report))
}

fn check_header(root: &Value, detail: &Value) -> ApiResult<()> {
    let fields = header_leaf_fields(root);
    for (name, expected) in [
        ("SpStatus", "SpStatus"),
        ("CurSp", "CurSp"),
        ("remark", "Remark"),
    ] {
        let mut matches = fields
            .iter()
            .filter(|field| field_dbname(field).eq_ignore_ascii_case(name));
        let field = matches.next().ok_or_else(mismatch)?;
        if matches.next().is_some()
            || field["dbname"] != name
            || !detail[expected].is_string()
            || field["value"] != detail[expected]
        {
            return Err(mismatch());
        }
    }
    if detail["Intro2"] != detail["Remark"] {
        return Err(mismatch());
    }
    Ok(())
}

fn check_line(line: &Value, cells: &Value, columns: &[(String, usize)]) -> ApiResult<()> {
    let object = line.as_object().ok_or_else(mismatch)?;
    if object.len() != columns.len()
        || cells
            .as_array()
            .is_none_or(|row| row.len() != columns.len())
    {
        return Err(mismatch());
    }
    for (name, index) in columns {
        if name == "id" {
            continue;
        }
        let cell = &cells[*index];
        let value = object.get(name).ok_or_else(mismatch)?;
        let equal = match value {
            Value::String(text) => {
                cell == text
                    || (name == "sysIcusIInheritIdIidI4091"
                        && text == "0"
                        && cell.as_u64() == Some(0))
            }
            Value::Number(number) => cell == value || cell.as_str() == Some(number.as_str()),
            Value::Bool(boolean) => {
                cell == value || cell.as_str() == Some(if *boolean { "True" } else { "False" })
            }
            _ => false,
        };
        if !equal {
            return Err(mismatch());
        }
    }
    Ok(())
}

impl Row {
    fn targets(&self) -> BTreeMap<String, String> {
        let mut values = self.fields.clone();
        if let Some(business) = &self.business_type {
            values.insert(BUSINESS_TYPE_DBNAME.into(), business.clone());
        }
        values
    }
}

impl Request {
    pub fn updates(&self) -> ApiResult<Vec<DetailRowRequest>> {
        let invalid = || ApiError::bad("补全字段或原值不完整");
        if self.customer_id == 0
            || self.expected_number.trim().is_empty()
            || self.expected_number.trim() != self.expected_number
            || self.expected_contract_version.trim().is_empty()
            || self.expected_non_address_digest.is_empty()
            || self.shipping_selection.as_ref().is_some_and(|selection| {
                selection.address_id.is_empty() || selection.expected_address_version.is_empty()
            })
        {
            return Err(invalid());
        }
        self.rows
            .iter()
            .map(|row| {
                let targets = row.targets();
                if !targets.keys().eq(row.expected_fields.keys())
                    || row.fields.keys().any(|key| {
                        !matches!(
                            key.strip_prefix("sysIcusIInheritIdIidI"),
                            Some("4023" | "4089" | "4090" | "4091")
                        )
                    })
                    || targets.values().any(|value| {
                        value.trim().is_empty()
                            || value.trim() != value
                            || value.starts_with("__json:")
                    })
                {
                    return Err(invalid());
                }
                Ok(DetailRowRequest {
                    row_id: row.row_id,
                    business_type: row.business_type.clone(),
                    fields: row.fields.clone(),
                })
            })
            .collect()
    }

    pub async fn prepare(
        &self,
        state: &AppState,
        ord: u64,
        updates: &[RowUpdate],
    ) -> ApiResult<Plan> {
        let (mut detail, report) = read(
            state,
            ord,
            &self.expected_number,
            &self.expected_contract_version,
        )
        .await?;
        if report["reported_customer_id"] != self.customer_id
            || detail["SpStatus"] != "无需审批"
            || detail["CurSp"] != ""
            || report["non_address_digest"] != self.expected_non_address_digest
            || !report["shipping_address"].is_null()
        {
            return Err(mismatch());
        }
        let session = state.save_session.as_ref().ok_or_else(mismatch)?;
        let mut context = fetch_contract_modify_context(&state.upstream, session, ord).await?;
        if context.page.savetimestamp != self.expected_contract_version
            || context.customer_id != self.customer_id
            || context.page.uistate != "modify"
            || !matches!(context.address.state, TargetAddressState::Empty)
        {
            return Err(mismatch());
        }
        approval_allows_write(context.approval)?;
        check_header(&context.page.root, &detail)?;
        let prepared =
            contracts::build_save_form(&context.page, updates).map_err(|_| mismatch())?;
        if !prepared.notes.is_empty() {
            return Err(mismatch());
        }
        let mut lines = BTreeMap::new();
        for line in detail["contractlist"].as_array_mut().ok_or_else(mismatch)? {
            let id = contracts::canonical_row_id(&line["Id"]).ok_or_else(mismatch)?;
            if line
                .as_object()
                .ok_or_else(mismatch)?
                .keys()
                .any(|key| key != "Id" && key.trim().eq_ignore_ascii_case("id"))
                || lines.insert(id, line).is_some()
            {
                return Err(mismatch());
            }
        }
        if !lines.keys().eq(prepared.row_ids.iter()) {
            return Err(mismatch());
        }
        let mut changed = false;
        let grid = contracts::find_grid_by_id(&context.page.root, contracts::CONTRACT_LIST)
            .ok_or_else(mismatch)?;
        let columns = contracts::save_columns(grid);
        let id_col = columns
            .iter()
            .find(|(name, _)| name == "id")
            .ok_or_else(mismatch)?
            .1;
        let mut patched = grid.rows.to_vec();
        let mut seen = BTreeSet::new();
        for cells in &mut patched {
            let id = contracts::canonical_row_id(&cells[id_col]).ok_or_else(mismatch)?;
            let line = lines.get_mut(&id).ok_or_else(mismatch)?;
            check_line(line, cells, &columns)?;
            if !seen.insert(id) {
                return Err(mismatch());
            }
            if let Some(row) = self.rows.iter().find(|row| row.row_id == id) {
                for (key, value) in row.targets() {
                    let index = columns
                        .iter()
                        .find(|(name, _)| name == &key)
                        .ok_or_else(mismatch)?
                        .1;
                    let old = &row.expected_fields[&key];
                    if line[&key].as_str() != Some(old) {
                        return Err(mismatch());
                    }
                    changed |= old != &value;
                    cells[index] = json!(value);
                    line[&key] = json!(value);
                }
            }
        }
        if seen != prepared.row_ids || (!changed && self.shipping_selection.is_none()) {
            return Err(mismatch());
        }
        let address = if let Some(selection) = &self.shipping_selection {
            writable_address_columns(&context.address.columns)?;
            Some(
                resolve_source_address(
                    &state.upstream,
                    self.customer_id,
                    &selection.address_id,
                    &selection.expected_address_version,
                )
                .await?,
            )
        } else {
            None
        };
        replace_rows(&mut context.page.root, &patched)?;
        let empty = ShippingSnapshot {
            recipient: None,
            mobile: None,
            phone: None,
            address: None,
            postal_code: None,
        };
        let strict = build_shipping_form(
            &context.page,
            &context.address,
            address.as_ref().unwrap_or(&empty),
        )?;
        let mut form = prepared.form;
        if form.len() != strict.len() {
            return Err(mismatch());
        }
        let mut keys = HashSet::new();
        for (name, value) in &mut form {
            if !keys.insert(name.as_str()) {
                return Err(mismatch());
            }
            let (_, expected) = strict
                .iter()
                .find(|(key, _)| key == name)
                .ok_or_else(mismatch)?;
            if name == "b_f_sv_addresslist" && address.is_some() {
                value.clone_from(expected);
            } else if value != expected {
                return Err(mismatch());
            }
        }
        let version = format!("r{:032x}", rand::random::<u128>());
        form.extend([
            ("__customer".into(), self.customer_id.to_string()),
            ("__commit_version".into(), version.clone()),
            ("__completion".into(), "1".into()),
        ]);
        if let Some(selection) = &self.shipping_selection {
            form.extend([
                ("__address".into(), selection.address_id.clone()),
                (
                    "__address_version".into(),
                    selection.expected_address_version.clone(),
                ),
            ]);
        }
        Ok(Plan {
            form,
            version,
            detail,
            address,
            page: context.page.root,
        })
    }
}

fn replace_rows(root: &mut Value, rows: &[Value]) -> ApiResult<()> {
    fn visit(node: &mut Value, rows: &[Value]) -> usize {
        match node {
            Value::Object(map)
                if map.get("id").and_then(Value::as_str) == Some(contracts::CONTRACT_LIST)
                    && map.contains_key("rows") =>
            {
                map.insert("rows".into(), Value::Array(rows.to_vec()));
                1
            }
            Value::Object(map) => map.values_mut().map(|child| visit(child, rows)).sum(),
            Value::Array(items) => items.iter_mut().map(|child| visit(child, rows)).sum(),
            _ => 0,
        }
    }
    if visit(root, rows) != 1 {
        return Err(mismatch());
    }
    Ok(())
}

impl Plan {
    pub async fn verify(mut self, state: &AppState, ord: u64) -> ApiResult<(bool, bool)> {
        let (detail, report) = read(
            state,
            ord,
            self.detail["Htid"].as_str().ok_or_else(mismatch)?,
            &self.version,
        )
        .await?;
        let context = fetch_contract_context(
            &state.upstream,
            state.save_session.as_ref().ok_or_else(mismatch)?,
            ord,
        )
        .await?;
        let shipping = &report["shipping_address"];
        let address_matches = if let Some(address) = &self.address {
            let fields = json!(address);
            ["recipient", "mobile", "phone", "address", "postal_code"]
                .iter()
                .all(|key| shipping[*key].as_str() == Some(fields[*key].as_str().unwrap_or("")))
                && shipping["delivery_remark"] == ""
                && shipping["area_key"] == "0"
        } else {
            shipping.is_null()
        };
        let pending = detail["SpStatus"] == "待审批";
        if pending {
            self.detail["SpStatus"] = json!("待审批");
            self.detail["CurSp"] = detail["CurSp"].clone();
            for group in self.page["groups"].as_array_mut().ok_or_else(mismatch)? {
                for field in group["fields"].as_array_mut().ok_or_else(mismatch)? {
                    if field["dbname"] == "CurSp" && field["value"] == "" {
                        field["value"] = detail["CurSp"].clone();
                    }
                    if field["dbname"] == "SpStatus" && field["value"] == "无需审批" {
                        field["value"] = json!("待审批");
                    }
                }
            }
        }
        Ok((
            detail == self.detail
                && address_matches
                && snapshot_from_state(&context.address.state)? == self.address
                && context.page.savetimestamp == self.version
                && preserve::unchanged(&self.page, &context.page.root),
            pending,
        ))
    }
}

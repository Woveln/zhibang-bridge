//! OpenAPI 独立对账。只读详情不具备创建归属证明，也不能核销 Web 提交日志。
use super::*;
use anyhow::ensure;

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    expected_number: String,
    #[serde(default)]
    expected_non_address_digest: Option<String>,
    expected_contract_version: Option<String>,
}

impl Request {
    pub(crate) fn validate(&self) -> ApiResult<()> {
        let n = &self.expected_number;
        if n.trim().is_empty() || n.trim() != n || n.chars().any(char::is_control) {
            return Err(invalid("必须提供精确的合同编号"));
        }
        if self
            .expected_non_address_digest
            .as_ref()
            .is_some_and(|s| !valid_opaque_id(s, "bill1_"))
        {
            return Err(invalid("整单核对摘要格式错误"));
        }
        Ok(())
    }
}

fn positive(value: &Value) -> Result<u64> {
    let s = value.as_str().context("主键不是文本")?;
    let id = s.parse::<u64>().context("主键不是整数")?;
    ensure!(id > 0 && id.to_string() == s, "主键不是规范正整数");
    Ok(id)
}

fn address(row: &Value) -> Result<Value> {
    let obj = row.as_object().context("地址行不是对象")?;
    ensure!(obj.len() == 8, "地址行列数变化");
    let text = |key: &str| -> Result<&str> {
        row[key].as_str().context("地址字段缺失或类型异常")
    };
    let key = text("addressId")?;
    positive(&row["addressId"])?;
    let area = text("Areaid")?;
    if area != "0" {
        positive(&row["Areaid"])?;
    }
    let values = [
        text("receiver")?,
        text("mobile")?,
        text("phone")?,
        text("AllAddress")?,
        text("zip")?,
    ];
    ensure!(
        values.iter().any(|s| !s.trim().is_empty()),
        "非空地址行缺少全部收件信息"
    );
    Ok(
        json!({"source_key":key,"area_key":area,"recipient":values[0],"mobile":values[1],
        "phone":values[2],"address":values[3],"postal_code":values[4],"delivery_remark":text("DeliveryRemark")?}),
    )
}

fn kind(value: Option<&Value>) -> &'static str {
    match value {
        None => "missing",
        Some(Value::Null) => "null",
        Some(Value::String(s)) if s.is_empty() => "empty_string",
        Some(Value::String(s)) if s == "0" => "string_zero",
        Some(Value::String(s)) if s.trim().is_empty() => "blank_string",
        Some(Value::String(_)) => "string",
        Some(Value::Number(n)) if n.as_i64() == Some(0) => "integer_zero",
        Some(Value::Number(_)) => "number",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Object(_)) => "object",
        Some(Value::Array(_)) => "array",
    }
}

fn field_types(line: &Value) -> Result<Value> {
    let line = line.as_object().context("明细行不是对象")?;
    let mut report = serde_json::Map::new();
    for suffix in ["4023", "4093", "4103", "4091", "4955", "4962"] {
        let exact = format!("sysIcusIInheritIdIidI{suffix}");
        let alternatives: BTreeMap<_, _> = line
            .iter()
            .filter(|(k, _)| *k != &exact && k.ends_with(suffix))
            .map(|(k, v)| (k, kind(Some(v))))
            .collect();
        report.insert(
            suffix.into(),
            json!({"exact":kind(line.get(&exact)),"other_suffix_keys":alternatives}),
        );
    }
    Ok(
        json!({"fields":report,"logistics_company":line.get("sysIcusIInheritIdIidI4023").and_then(Value::as_str)}),
    )
}

pub(crate) struct UniqueKeys;

impl<'de> serde::de::Visitor<'de> for UniqueKeys {
    type Value = ();
    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("无重复键的 JSON")
    }
    fn visit_map<M: serde::de::MapAccess<'de>>(
        self,
        mut map: M,
    ) -> std::result::Result<(), M::Error> {
        let mut keys = std::collections::HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !keys.insert(key) {
                return Err(serde::de::Error::custom("重复键"));
            }
            map.next_value::<UniqueKeys>()?;
        }
        Ok(())
    }
    fn visit_seq<S: serde::de::SeqAccess<'de>>(
        self,
        mut seq: S,
    ) -> std::result::Result<(), S::Error> {
        while seq.next_element::<UniqueKeys>()?.is_some() {}
        Ok(())
    }
    fn visit_bool<E>(self, _: bool) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<(), E> {
        Ok(())
    }
}

impl<'de> Deserialize<'de> for UniqueKeys {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> std::result::Result<Self, D::Error> {
        input.deserialize_any(Self)?;
        Ok(Self)
    }
}

pub(crate) fn detail_data(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice::<UniqueKeys>(bytes)?;
    let mut envelope: Value = serde_json::from_slice(bytes).context("详情非 JSON")?;
    let fields = envelope.as_object().context("详情信封不是对象")?;
    ensure!(
        fields
            .keys()
            .all(|name| matches!(name.as_str(), "Code" | "Data" | "Msg"))
            && envelope["Code"].as_u64() == Some(200)
            && fields.get("Msg").is_none_or(|msg| matches!(
                msg.as_str(),
                Some(
                    "" | "OK"
                        | "成功"
                        | "操作成功"
                        | "查询成功"
                        | "获取成功"
                        | "success"
                        | "Success"
                )
            )),
        "详情信封异常或未成功"
    );
    let data = envelope["Data"].as_object().context("缺少 Data")?;
    let owner = data.get("CompanyId").and_then(Value::as_u64);
    for (name, value) in data {
        let alias = name.trim().to_ascii_lowercase();
        if matches!(alias.as_str(), "companyid" | "ord" | "contractlist") {
            ensure!(
                matches!(name.as_str(), "CompanyId" | "ord" | "contractlist"),
                "主键或明细别名冲突"
            );
        }
        if matches!(alias.as_str(), "company" | "customerid") && owner.is_some() {
            if alias == "company"
                && value.as_str().is_some_and(|text| {
                    !text.trim().is_empty()
                        && !text.trim().bytes().all(|byte| byte.is_ascii_digit())
                })
            {
                continue;
            }
            ensure!(
                value.as_u64() == owner
                    || value.as_str() == owner.map(|key| key.to_string()).as_deref(),
                "客户主键冲突"
            );
        }
    }
    Ok(envelope["Data"].take())
}

pub(crate) fn parse(bytes: &[u8], ord: u64, request: &Request, simulator: bool) -> Result<Value> {
    let mut document = detail_data(bytes)?;
    let data = document.as_object_mut().context("缺少 Data")?;
    let number = data
        .get("Htid")
        .and_then(Value::as_str)
        .context("缺少 Htid")?;
    ensure!(
        number == request.expected_number
            && data
                .iter()
                .filter(|(k, _)| k.trim().eq_ignore_ascii_case("Htid"))
                .all(|(_, v)| v == number),
        "合同编号不一致"
    );
    for key in [
        "ord",
        "CompanyId",
        "contractlist",
        "addresslist",
        "SpStatus",
        "CurSp",
    ] {
        ensure!(
            !data
                .keys()
                .any(|other| other != key && other.trim().eq_ignore_ascii_case(key)),
            "详情存在冲突列"
        );
    }
    let reported_ord = data
        .get("ord")
        .map(|v| v.as_u64().context("ord 类型异常"))
        .transpose()?;
    ensure!(reported_ord.is_none_or(|id| id == ord), "合同主键不符");
    let customer = data
        .get("CompanyId")
        .map(|v| v.as_u64().filter(|id| *id > 0).context("客户主键异常"))
        .transpose()?;
    ensure!(
        data.get("SpStatus")
            .and_then(Value::as_str)
            .is_some_and(|v| !v.trim().is_empty()),
        "审批状态缺失"
    );
    ensure!(
        data.get("CurSp")
            .is_none_or(|v| v.is_null() || v.is_string()),
        "审批人类型异常"
    );
    if data["SpStatus"].as_str().map(str::trim) == Some("待审批") {
        ensure!(
            data.get("CurSp")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()),
            "待审批缺少审批人"
        );
    }
    let rows = data.remove("addresslist").context("缺少地址列表")?;
    let shipping = match rows.as_array().context("地址列表类型变化")?.as_slice() {
        [] => Value::Null,
        [row] => address(row)?,
        _ => bail!("存在多条地址"),
    };
    let lines = data
        .get("contractlist")
        .and_then(Value::as_array)
        .filter(|v| !v.is_empty())
        .context("缺少合同明细")?;
    let diagnostics = lines.iter().map(field_types).collect::<Result<Vec<_>>>()?;
    let day_aliases: BTreeMap<_, _> = data
        .iter()
        .filter(|(key, _)| *key != "FkDays" && key.trim().eq_ignore_ascii_case("FkDays"))
        .map(|(key, value)| (key.clone(), kind(Some(value))))
        .collect();
    if simulator {
        if let Some(mirror) = data.remove("address") {
            let field = |key: &str| shipping[key].as_str().unwrap_or("");
            ensure!(
                mirror
                    == json!({"receiver":field("recipient"),"mobile":field("mobile"),"phone":field("phone"),"AllAddress":field("address"),"zip":field("postal_code")}),
                "派生地址镜像不一致"
            );
        }
    }
    let version = if simulator {
        data.remove("contract_version")
    } else {
        data.get("contract_version").cloned()
    };
    ensure!(
        !simulator
            || request.expected_non_address_digest.is_none()
            || request.expected_contract_version.is_some(),
        "缺少核对版本"
    );
    if let Some(expected) = &request.expected_contract_version {
        ensure!(
            !expected.trim().is_empty()
                && version.as_ref().and_then(Value::as_str) == Some(expected),
            "提交版本不一致"
        );
    }
    ensure!(
        version
            .as_ref()
            .is_none_or(|value| value.as_str().is_some_and(|text| !text.trim().is_empty())),
        "版本异常"
    );
    let digest = format!("bill1_{}", hash_b64(&serde_json::to_vec(&(ord, &data))?));
    let same = request
        .expected_non_address_digest
        .as_ref()
        .map(|v| v == &digest);
    Ok(json!({
        "ok": true,
        "write_allowed": false,
        "requested_ord": ord,
        "contract_version":version,
        "reported_ord": reported_ord,
        "reported_customer_id": customer,
        "number": request.expected_number,
        "ownership_verified": false,
        "shipping_address": shipping,
        "approval_status": data["SpStatus"],
        "current_approver": data.get("CurSp"),
        "non_address_digest": digest,
        "non_address_matches": same,
        "field_types": {"FkDays":kind(data.get("FkDays")), "day_aliases":day_aliases, "lines":diagnostics}
    }))
}

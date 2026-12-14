//! 合同明细物流公司列跳过原因：只根据本次修改页表头分类，不记录业务内容。

use serde_json::Value;

/// 本次物流补写使用的完整列名；只用于匹配，不写入诊断日志。
pub(super) const TARGET_DBNAME: &str = "sysIcusIInheritIdIidI4023";
/// 专用日志 target，便于运维按固定原因码筛选。
pub(super) const LOG_TARGET: &str = "contract_logistics_skip";
/// 原始标题的精确文本；只用于识别同名候选，不把标题值写入日志。
const TARGET_TITLE: &str = "物流公司";
/// 自定义字段列名的实例前缀；同名候选必须完整符合该格式才作为线索。
const CUSTOM_FIELD_PREFIX: &str = "sysIcusIInheritIdIidI";

/// 物流公司列被跳过的固定原因码。变体名就是日志中的 `reason` 值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    /// 完整键缺失，且没有可识别的同名候选。
    MissingKey,
    /// 完整键缺失，但缺少足以判断同名候选的名称证据。
    MissingKeyNameUnknown,
    /// 完整键缺失，存在唯一的同名异键候选；仅作调查线索，不代表应换列。
    MissingKeySameTitleCandidate,
    /// 完整键缺失，但同名候选或候选列名存在歧义。
    MissingKeyAmbiguousTitle,
    /// 原始表头中存在多个目标键。
    DuplicateKey,
    /// 目标键存在，但 `cansave` 为布尔 `false`。
    CansaveFalse,
    /// 目标键存在，但缺少 `cansave`。
    CansaveMissing,
    /// 目标键存在，但 `cansave` 为 `null`。
    CansaveNull,
    /// 目标键存在，但 `cansave` 不是布尔值。
    CansaveTypeMismatch,
    /// 目标键和布尔 `true` 均存在却仍被跳过；正常保存路径不应出现。
    UnexpectedFiltered,
}

/// 根据已选 `contractlist` 的原始表头分类。函数不读取行数据或请求值。
pub(super) fn classify(headers: &[Value]) -> Reason {
    let mut exact = headers
        .iter()
        .filter(|header| header["dbname"] == TARGET_DBNAME);
    if let Some(header) = exact.next() {
        if exact.next().is_some() {
            return Reason::DuplicateKey;
        }
        return match header.get("cansave") {
            None => Reason::CansaveMissing,
            Some(Value::Null) => Reason::CansaveNull,
            Some(Value::Bool(false)) => Reason::CansaveFalse,
            Some(Value::Bool(true)) => Reason::UnexpectedFiltered,
            Some(_) => Reason::CansaveTypeMismatch,
        };
    }

    let mut named = headers
        .iter()
        .filter(|header| header["title"] == TARGET_TITLE);
    let Some(candidate) = named.next() else {
        // 只有每个表头都有可用的原始标题、且没有同名候选时，才能明确完整键缺失。
        let titles_present = headers.iter().all(|header| {
            header["title"]
                .as_str()
                .is_some_and(|title| !title.trim().is_empty() && title == title.trim())
        });
        return if titles_present {
            Reason::MissingKey
        } else {
            Reason::MissingKeyNameUnknown
        };
    };
    if named.next().is_some() {
        return Reason::MissingKeyAmbiguousTitle;
    }

    let Some(dbname) = candidate["dbname"].as_str() else {
        return Reason::MissingKeyNameUnknown;
    };
    if !is_plausible_custom_dbname(dbname)
        || headers
            .iter()
            .filter(|header| header["dbname"] == dbname)
            .nth(1)
            .is_some()
    {
        // 候选键名不合格式或重复时不输出原名，也不能判定它就是目标列。
        return if is_plausible_custom_dbname(dbname) {
            Reason::MissingKeyAmbiguousTitle
        } else {
            Reason::MissingKeyNameUnknown
        };
    }
    Reason::MissingKeySameTitleCandidate
}

/// 判断名称是否符合当前实例的自定义字段格式：前缀加无前导零的正整数。
fn is_plausible_custom_dbname(dbname: &str) -> bool {
    dbname.strip_prefix(CUSTOM_FIELD_PREFIX).is_some_and(|id| {
        !id.is_empty() && !id.starts_with('0') && id.bytes().all(|b| b.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn savable_target_is_only_a_defensive_unexpected_filter() {
        let headers = [json!({"dbname": TARGET_DBNAME, "cansave": true})];
        let grid = super::super::GridView {
            headers: &headers,
            rows: &[],
        };
        assert_eq!(super::super::save_columns(grid).len(), 1);
        assert_eq!(classify(&headers), Reason::UnexpectedFiltered);
    }
}

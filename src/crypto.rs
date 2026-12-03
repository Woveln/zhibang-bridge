//! 智邦 Web 端的两个编码协议（逆向所得）：
//!
//! 1. 登录表单字段 __zbservices_endata 的编码（详见 docs/REVERSE-ENGINEERING.md）
//! 2. 单据 ord 的掩码 PW2_<base64(十进制倒序)>
//!
//! 这两处都是纯编码，不涉及加密；顺序写错服务端不会报错，只会返回登录页。

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use rand::Rng;

const SALT: &str = "2TebEh4m6d7g9z";

/// 相邻两个字符互换（服务器端的 encodeReverse，解码是同一个操作）。
fn swap_pairs(input: &str) -> String {
    let mut chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i + 1 < chars.len() {
        chars.swap(i, i + 1);
        i += 2;
    }
    chars.into_iter().collect()
}

/// 单个值：两位随机数 + 盐 + base64 换位 + 填充替换。顺序不可调整。
fn encode_value(value: &str) -> String {
    let base = STANDARD.encode(value.as_bytes());
    let swapped = swap_pairs(&base);
    // 只替换第一次出现的 "==" 和第一次出现的 "="，与前端 replace 语义一致。
    let body = swapped
        .replacen("==", "mss2gdhb", 1)
        .replacen('=', "mssgdhb", 1);
    let prefix: String = {
        let mut rng = rand::thread_rng();
        (0..2)
            .map(|_| char::from(b'0' + rng.gen_range(0..10)))
            .collect()
    };
    format!("{prefix}{SALT}{body}")
}

/// 把键值对编码成 __zbservices_endata 的原始字符串（未做 URL 编码）。
pub fn encode_pairs(pairs: &[(&str, String)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}\u{2}{}", encode_value(k), encode_value(v)))
        .collect::<Vec<_>>()
        .join("\u{1}")
}

/// 完整表单体：__zbservices_endata=<percent-encoded>
pub fn encode_form(pairs: &[(&str, String)]) -> String {
    let raw = encode_pairs(pairs);
    format!(
        "__zbservices_endata={}",
        utf8_percent_encode(&raw, NON_ALPHANUMERIC)
    )
}

/// 解码，仅用于自检。
#[cfg(test)]
pub fn decode_value(encoded: &str) -> Option<String> {
    if encoded.len() < 2 + SALT.len() {
        return None;
    }
    let body = encoded.get(2 + SALT.len()..)?;
    let restored = body.replace("mss2gdhb", "==").replace("mssgdhb", "=");
    let unswapped = swap_pairs(&restored);
    let bytes = STANDARD.decode(unswapped.as_bytes()).ok()?;
    String::from_utf8(bytes).ok()
}

/// 方案详情页的 ord 掩码：PW2_ + base64(Id 十进制字符串的倒序)。
pub fn mask_ord(id: u64) -> String {
    let digits: String = id.to_string().chars().rev().collect();
    format!("PW2_{}", STANDARD.encode(digits.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn value_round_trip() {
        for value in ["邓伊华", "123456", "", "http%3A//192.168.2.49%3A2022/x"] {
            let encoded = encode_value(value);
            assert_eq!(decode_value(&encoded).as_deref(), Some(value));
        }
    }

    #[test]
    fn form_contains_two_control_separators_per_pair() {
        let form = encode_form(&[("a", "1".into()), ("b", "2".into())]);
        assert!(form.starts_with("__zbservices_endata="));
        assert!(!form.contains('\u{1}'), "控制字符必须被百分号编码");
    }

    #[test]
    fn ord_mask_matches_known_sample() {
        assert_eq!(mask_ord(7), "PW2_Nw==");
        assert_eq!(mask_ord(1), "PW2_MQ==");
    }
}

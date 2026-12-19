/// 商品档案只把票据名称写在相邻的灰色单元格里。字段缺失与真实空值必须区分。
pub fn parse(html: &str) -> Option<Vec<String>> {
    const LABEL: &str = r#"<td><div align="right">可开具票据类型：</div></td>"#;
    let (_, after) = html.split_once(LABEL)?;
    if after.contains(LABEL) || html.contains('�') || html.contains("无权限") {
        return None;
    }
    let attributes = after.trim_start().strip_prefix("<td")?;
    if !attributes.as_bytes().first()?.is_ascii_whitespace() {
        return None;
    }
    let cell = attributes
        .trim_ascii_start()
        .strip_prefix(r#"class="gray""#)?
        .trim_start()
        .strip_prefix('>')?;
    let (text, _) = cell.split_once("</td>")?;
    let decoded = text.replace("&nbsp;", "\u{a0}").replace("&#160;", "\u{a0}");
    if decoded.contains(['<', '>', '&']) {
        return None;
    }
    let mut names = Vec::new();
    for name in decoded
        .split('\u{a0}')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if name.chars().any(char::is_control) || names.iter().any(|s| s == name) {
            return None;
        }
        names.push(name.to_owned());
    }
    Some(names)
}

#[cfg(test)]
mod tests {
    use super::parse;

    fn page(value: &str) -> String {
        format!(
            r#"<td class="gray">&nbsp;含税</td> <td><div align="right">可开具票据类型：</div></td> <td class="gray" > {value} </td> <td height="27"><div align="right">提成比例：</div></td>"#
        )
    }

    #[test]
    fn reads_empty_single_and_multiple_names() {
        assert_eq!(parse(&page("")).unwrap().len(), 0);
        assert_eq!(
            parse(&page("&nbsp;增值税专用发票（13%）")).unwrap(),
            ["增值税专用发票（13%）"]
        );
        assert_eq!(
            parse(&page(
                "&nbsp;增值税专用发票（13%）&nbsp;增值税专用发票（9%）&nbsp;增值税专用发票（6%）"
            ))
            .unwrap(),
            [
                "增值税专用发票（13%）",
                "增值税专用发票（9%）",
                "增值税专用发票（6%）"
            ]
        );
    }

    #[test]
    fn reads_indented_product_cells_with_multiple_spaces() {
        let page = |value: &str| {
            format!(
            "<td><div align=\"right\">可开具票据类型：</div></td>\r\n                  <td  class=\"gray\"  >\r\n                              {value}\r\n                      </td>"
        )
        };
        assert_eq!(parse(&page("")), Some(vec![]));
        let types = [
            "增值税专用发票（13%）",
            "增值税专用发票（9%）",
            "增值税专用发票（6%）",
        ];
        let html = page(&format!("&nbsp;{}", types.join("&nbsp;")));
        assert_eq!(parse(&html).unwrap(), types);
        assert_eq!(
            parse(&html.replace("td  class", "td\tclass")).unwrap(),
            types
        );
        assert!(parse(&html.replace("td  class", "tdclass")).is_none());
    }

    #[test]
    fn rejects_ambiguous_or_changed_markup() {
        for bad in [
            page("<span>专票</span>"),
            page("专票&nbsp;专票"),
            page("专票").repeat(2),
            page("").replace("gray", "other"),
            page("&unknown;"),
            page("无权限"),
            String::new(),
        ] {
            assert_eq!(parse(&bad), None);
        }
    }
}

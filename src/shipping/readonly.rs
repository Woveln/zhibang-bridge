use super::*;
use anyhow::ensure;

fn selection(customers: &str, contract: &str) -> Result<([u64; 2], u64)> {
    let positive = |raw: &str| -> Result<u64> {
        let id = raw.parse::<u64>().context("样本编号格式错误")?;
        ensure!(id > 0 && raw == id.to_string(), "样本编号必须为规范正整数");
        Ok(id)
    };
    let (first, second) = customers.split_once(',').context("需要两个客户")?;
    let ids = [positive(first)?, positive(second)?];
    ensure!(ids[0] != ids[1], "客户不能重复");
    Ok((ids, positive(contract)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    customers: [u64; 2],
    rows: [Expected; 2],
    #[serde(default)]
    second_rows: Vec<Expected>,
    contract: Option<u64>,
    selected: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    key: String,
    snapshot: ShippingSnapshot,
}

impl Sample {
    fn validate(&self, customers: [u64; 2]) -> Result<()> {
        ensure!(self.customers == customers, "样本客户或顺序不符");
        let mut keys = HashSet::new();
        for row in self.rows.iter().chain(&self.second_rows) {
            ensure!(keys.insert(&row.key), "样本主键重复");
            let snapshot = &row.snapshot;
            ensure!(
                row.key != "0"
                    && [
                        Some(&row.key),
                        snapshot.recipient.as_ref(),
                        snapshot.mobile.as_ref(),
                        snapshot.phone.as_ref(),
                        snapshot.address.as_ref(),
                        snapshot.postal_code.as_ref()
                    ]
                    .into_iter()
                    .all(|field| field.is_some_and(|text| !text.is_empty() && text.trim() == text)),
                "样本主键或五项不完整"
            );
        }
        Ok(())
    }
}

pub(crate) async fn run(contract: bool) -> Result<()> {
    let contract_id = if contract {
        std::env::var("ZB_SAMPLE_CONTRACT")?
    } else {
        "1".into()
    };
    let (customers, ord) = selection(&std::env::var("ZB_SAMPLE_CUSTOMERS")?, &contract_id)?;
    let cfg = Arc::new(Config::from_env().map_err(|_| anyhow!("只读配置无效"))?);
    ensure!(
        !contract || crate::is_loopback_base_url(&cfg.base_url),
        "合同阶段仅允许离线回环"
    );
    let sample: Sample = serde_json::from_reader(std::io::stdin().lock())
        .map_err(|_| anyhow!("独立样本格式错误"))?;
    sample.validate(customers)?;
    let selected = if contract {
        ensure!(sample.contract == Some(ord), "指定合同不符");
        Some(
            sample
                .rows
                .iter()
                .find(|row| Some(&row.key) == sample.selected.as_ref())
                .context("选中行不在样本中")?,
        )
    } else {
        None
    };
    let http = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(cfg.http_timeout)
        .build()?;
    let (user, password) = cfg.save_credentials().context("缺少保存身份")?;
    let session = Arc::new(SessionManager::with_credentials(
        cfg.clone(),
        http.clone(),
        user,
        password,
    ));
    let upstream = Upstream::new(cfg, http, session.clone());
    for (index, customer) in customers.into_iter().enumerate() {
        let rows = fetch_customer_address_rows(&upstream, customer)
            .await
            .map_err(|_| anyhow!("列表读取失败"))?;
        let expected: &[Expected] = if index == 0 {
            &sample.rows
        } else {
            &sample.second_rows
        };
        ensure!(
            rows.len() == expected.len()
                && expected.iter().all(|item| {
                    rows.iter()
                        .any(|row| row.raw_id == item.key && row.snapshot == item.snapshot)
                }),
            "客户列表与独立样本不符"
        );
    }
    if let Some(expected) = selected {
        let context = fetch_contract_context(&upstream, &session, ord)
            .await
            .map_err(|_| anyhow!("合同详情读取失败"))?;
        ensure!(
            context.customer_id == customers[0] && context.page.root["ord"].as_u64() == Some(ord),
            "合同或客户不符"
        );
        let [row] = context.address.rows.as_slice() else {
            bail!("合同地址行数异常")
        };
        ensure!(
            !row.unknown_nonempty
                && row.address_key.as_ref() == Some(&expected.key)
                && row.snapshot == expected.snapshot,
            "合同地址与选中行不符"
        );
    }
    println!(
        "{}",
        json!({"address_counts":[2,sample.second_rows.len()],"contract_checked":contract,"write_allowed":false})
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_two_distinct_customers_and_one_sample() {
        assert_eq!(selection("7,8", "48").unwrap(), ([7, 8], 48));
        for (customers, contract) in [
            ("7", "48"),
            ("7,7", "48"),
            ("7,8,9", "48"),
            ("07,8", "48"),
            ("7,8", "0"),
            ("7,8", "48,49"),
        ] {
            assert!(selection(customers, contract).is_err());
        }
    }
}

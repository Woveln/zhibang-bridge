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

pub(crate) async fn run() -> Result<()> {
    let (customers, ord) = selection(
        &std::env::var("ZB_SAMPLE_CUSTOMERS")?,
        &std::env::var("ZB_SAMPLE_CONTRACT")?,
    )?;
    let cfg = Arc::new(Config::from_env()?);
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
    let mut ids = HashSet::new();
    let mut counts = Vec::new();
    for customer in customers {
        let rows = fetch_customer_address_rows(&upstream, customer)
            .await
            .map_err(|_| anyhow!("列表读取失败"))?;
        counts.push(rows.len());
        ensure!(
            rows.into_iter().all(|row| ids.insert(row.raw_id)),
            "地址行键重叠，无法验证隔离"
        );
    }
    let context = fetch_contract_context(&upstream, &session, ord)
        .await
        .map_err(|_| anyhow!("合同详情读取失败"))?;
    ensure!(
        customers.contains(&context.customer_id),
        "合同客户不在样本中"
    );
    let snapshot =
        snapshot_from_state(&context.address.state).map_err(|_| anyhow!("合同地址结构变化"))?;
    println!(
        "{}",
        json!({"address_counts":counts,"sample_customer_matches":true,"has_address":snapshot.is_some(),"write_allowed":false})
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

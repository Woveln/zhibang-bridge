//! 运行时配置：全部来自环境变量，前缀 ZB_。
//!
//! 设计原则：凭据只从环境变量（或 *_FILE）读取，不落盘、不进日志。

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};

#[derive(Clone, Debug)]
pub struct Config {
    /// 智邦实例根地址，例如 http://192.168.2.49:2022
    pub base_url: String,
    /// 本进程监听地址，默认只监听回环
    pub bind: String,
    /// Web 会话账号（用于逆向接口的动态读取）
    pub web_user: String,
    pub web_password: String,
    /// OpenAPI 账号（用于转发 /webapi/v3/*）；未配置时仍可启动，转发按调用方身份或返回 config_error
    pub api_user: Option<String>,
    pub api_password: Option<String>,
    /// 合同明细写入账号（可选）：智邦合同明细自定义字段只能走老版 WebForms 保存，
    /// 需要具备「合同修改」权限的账号；与只读的 ZB_WEB_USER 分开配置，避免扩大读账号权限。
    pub save_user: Option<String>,
    pub save_password: Option<String>,
    pub http_timeout: Duration,
    /// 镜像与状态文件目录
    pub state_dir: PathBuf,
    /// 价格方案镜像刷新间隔，0 表示只在启动时和手动触发时刷新
    pub scheme_sync_interval: Duration,
    /// 旧式方案 Id 扫描上限，仅为配置兼容保留；正常镜像刷新读取客户价格策略分页
    pub scheme_scan_max_id: u32,
    /// 显式指定方案 Id 白名单；配置后镜像刷新跳过列表分页，直接读取这些详情页
    pub scheme_ids: Option<Vec<u32>>,
    /// 转发缓存 TTL，0 表示不缓存
    pub forward_cache_ttl: Duration,
    /// 自定义字段下拉选项（合同添加页）缓存 TTL，0 表示每次重新抓取
    pub field_options_ttl: Duration,
    /// 物流公司列表（设置物流公司页 + ?jax=zb 回调）缓存 TTL，0 表示每次重新抓取
    pub logistics_ttl: Duration,
    /// 客户收货地址列表读取开关，默认关闭。
    pub shipping_addresses_enabled: bool,
    /// 正式合同收货地址读取开关；与客户地址列表分开关，默认关闭。
    pub shipping_contract_enabled: bool,
    pub shipping_manual_enabled: bool,
    /// 新合同地址修改提交入口开关（Modify 表单路线），默认关闭，与旧 manual
    /// 开关独立；还须满足全部正式地址读取/写入/鉴权门禁。
    pub shipping_modify_enabled: bool,
    /// 只读 OpenAPI 对账，与 Web 列表和写入能力独立。
    pub shipping_observation_enabled: bool,
    pub detail_submissions_enabled: bool,
    /// 收货地址写入开关：默认关闭。正式上游还须显式打开合同地址开关，
    /// 并由部署方确认已完成授权样本验证。
    pub shipping_write_enabled: bool,
    /// 离线模拟模式：生产入口永远为 false（不读环境变量），仅测试构造可打开。
    shipping_simulator: bool,
    /// 参与缓存的路径前缀（逗号分隔）
    pub forward_cache_paths: Vec<String>,
    /// 调用方鉴权令牌；为空表示不校验（仅建议在回环监听时使用）
    pub access_token: Option<String>,
    pub shipping_list_token: Option<String>,
    /// OpenAPI token 复用的最长时长
    pub api_token_ttl: Duration,
    /// 是否输出 JSON 日志
    pub log_json: bool,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn required(name: &str) -> Result<String> {
    var(name).with_context(|| format!("缺少环境变量 {name}"))
}

fn secret(name: &str) -> Result<String> {
    if let Some(path) = var(&format!("{name}_FILE")) {
        return std::fs::read_to_string(&path)
            .with_context(|| format!("读取 {path} 失败"))
            .map(|s| s.trim().to_string());
    }
    required(name)
}

fn secret_optional(name: &str) -> Result<Option<String>> {
    if let Some(path) = var(&format!("{name}_FILE")) {
        let value = std::fs::read_to_string(&path)
            .with_context(|| format!("读取 {path} 失败"))?
            .trim()
            .to_string();
        return Ok((!value.is_empty()).then_some(value));
    }
    Ok(var(name))
}

fn list_token_file(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    let invalid = "ZB_SHIPPING_LIST_TOKEN_FILE 需要受限普通文件及单行非空令牌";
    anyhow::ensure!(
        std::fs::symlink_metadata(path).context(invalid)?.is_file(),
        "{invalid}"
    );
    let file = std::fs::File::open(path).context(invalid)?;
    let meta = file.metadata().context(invalid)?;
    anyhow::ensure!(meta.is_file(), "{invalid}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        anyhow::ensure!(
            matches!(meta.permissions().mode() & 0o7777, 0o400 | 0o600),
            "{invalid}"
        );
    }
    let mut raw = String::new();
    file.take(4097).read_to_string(&mut raw).context(invalid)?;
    let token = raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(&raw);
    anyhow::ensure!(
        raw.len() <= 4096
            && !token.is_empty()
            && token
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && byte != b','),
        "{invalid}"
    );
    Ok(token.to_owned())
}

fn seconds(name: &str, default: u64) -> Duration {
    Duration::from_secs(var(name).and_then(|v| v.parse().ok()).unwrap_or(default))
}

fn flag(name: &str) -> bool {
    var(name).is_some_and(|v| {
        let value = v.trim();
        value == "1" || value.eq_ignore_ascii_case("true")
    })
}

impl Config {
    pub fn from_env() -> Result<Self> {
        anyhow::ensure!(
            std::env::var_os("ZB_SHIPPING_LIST_TOKEN").is_none(),
            "列表专用令牌仅支持 ZB_SHIPPING_LIST_TOKEN_FILE"
        );
        let shipping_list_token = std::env::var_os("ZB_SHIPPING_LIST_TOKEN_FILE")
            .map(|path| list_token_file(std::path::Path::new(&path)))
            .transpose()?;
        let base_url = required("ZB_BASE_URL")?.trim_end_matches('/').to_string();
        anyhow::ensure!(
            base_url.starts_with("http://") || base_url.starts_with("https://"),
            "ZB_BASE_URL 必须以 http:// 或 https:// 开头"
        );

        let scheme_ids = var("ZB_SCHEME_IDS").map(|raw| {
            raw.split(',')
                .filter_map(|s| s.trim().parse::<u32>().ok())
                .collect::<Vec<_>>()
        });

        let save_user = secret_optional("ZB_SAVE_USER")?;
        let save_password = secret_optional("ZB_SAVE_PASSWORD")?;
        anyhow::ensure!(
            save_user.is_some() == save_password.is_some(),
            "ZB_SAVE_USER 与 ZB_SAVE_PASSWORD 必须同时配置（合同明细写入账号）"
        );

        Ok(Self {
            base_url,
            bind: var("ZB_BIND").unwrap_or_else(|| "127.0.0.1:8099".into()),
            web_user: if cfg!(feature = "shipping-readonly") {
                save_user.clone().context("缺少 ZB_SAVE_USER")?
            } else {
                required("ZB_WEB_USER")?
            },
            web_password: if cfg!(feature = "shipping-readonly") {
                save_password.clone().context("缺少 ZB_SAVE_PASSWORD")?
            } else {
                secret("ZB_WEB_PASSWORD")?
            },
            api_user: secret_optional("ZB_API_USER")?,
            api_password: secret_optional("ZB_API_PASSWORD")?,
            save_user,
            save_password,
            http_timeout: seconds("ZB_HTTP_TIMEOUT_SECONDS", 30),
            state_dir: PathBuf::from(var("ZB_STATE_DIR").unwrap_or_else(|| "./var".into())),
            scheme_sync_interval: seconds("ZB_SCHEME_SYNC_SECONDS", 1800),
            scheme_scan_max_id: var("ZB_SCHEME_SCAN_MAX_ID")
                .and_then(|v| v.parse().ok())
                .unwrap_or(50),
            scheme_ids,
            forward_cache_ttl: seconds("ZB_FORWARD_CACHE_SECONDS", 0),
            field_options_ttl: seconds("ZB_FIELD_OPTIONS_TTL_SECONDS", 300),
            logistics_ttl: seconds("ZB_LOGISTICS_TTL_SECONDS", 300),
            shipping_addresses_enabled: flag("ZB_SHIPPING_ADDRESSES_ENABLED"),
            shipping_manual_enabled: flag("ZB_SHIPPING_MANUAL_ENABLED"),
            shipping_modify_enabled: flag("ZB_SHIPPING_ADDRESS_MODIFY_ENABLED"),
            shipping_contract_enabled: flag("ZB_SHIPPING_CONTRACT_ENABLED"),
            shipping_observation_enabled: flag("ZB_SHIPPING_OBSERVATION_ENABLED"),
            detail_submissions_enabled: flag("ZB_DETAIL_SUBMISSIONS_ENABLED"),
            shipping_write_enabled: flag("ZB_SHIPPING_ADDRESS_WRITE_ENABLED"),
            shipping_simulator: false,
            forward_cache_paths: var("ZB_FORWARD_CACHE_PATHS")
                .unwrap_or_else(|| "/webapi/v3/".into())
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            access_token: var("ZB_ACCESS_TOKEN"),
            shipping_list_token,
            api_token_ttl: seconds("ZB_API_TOKEN_SECONDS", 1800),
            log_json: var("ZB_LOG_FORMAT").is_some_and(|v| v == "json"),
        })
    }

    pub fn web_login_url(&self) -> String {
        format!("{}/sysn/view/init/login.ashx", self.base_url)
    }

    /// 是否允许缓存某个转发路径
    pub fn caches_path(&self, path: &str) -> bool {
        self.forward_cache_ttl.as_secs() > 0
            && self.forward_cache_paths.iter().any(|p| path.starts_with(p))
    }

    /// 返回 OpenAPI 转发所需的账号；只配一个也算缺失，缺失项精确到变量名（空白值视为未配置）。
    pub fn api_credentials(&self) -> Result<(&str, &str), MissingApiCredentials> {
        let user = self.api_user.as_deref().filter(|v| !v.trim().is_empty());
        let password = self
            .api_password
            .as_deref()
            .filter(|v| !v.trim().is_empty());
        match (user, password) {
            (Some(user), Some(password)) => Ok((user, password)),
            _ => Err(MissingApiCredentials {
                missing: [
                    ("ZB_API_USER", user.is_none()),
                    ("ZB_API_PASSWORD", password.is_none()),
                ]
                .into_iter()
                .filter(|(_, missing)| *missing)
                .map(|(name, _)| name)
                .collect(),
            }),
        }
    }

    pub fn has_api_credentials(&self) -> bool {
        self.api_credentials().is_ok()
    }

    pub fn shipping_customer_list_read_enabled(&self) -> bool {
        self.shipping_addresses_enabled
            && (self.shipping_simulator
                || self
                    .access_token
                    .as_deref()
                    .or(self.shipping_list_token.as_deref())
                    .is_some_and(|token| !token.trim().is_empty()))
    }

    /// 合同收货地址 GET。正式上游必须同时打开地址列表与合同地址两个显式开关。
    pub fn shipping_contract_read_enabled(&self) -> bool {
        self.shipping_addresses_enabled
            && (self.shipping_simulator
                || (self.shipping_contract_enabled
                    && self
                        .access_token
                        .as_deref()
                        .is_some_and(|token| !token.trim().is_empty())
                    && self.save_credentials().is_some()))
    }

    /// 合同收货地址 PUT。正式上游还要求客户列表可读以核对冻结地址版本，
    /// 并依赖显式启用的单发账本；当前生产默认保持关闭。
    pub fn shipping_write_available(&self) -> bool {
        self.shipping_addresses_enabled
            && self.shipping_contract_read_enabled()
            && self.shipping_customer_list_read_enabled()
            && self.shipping_write_enabled
    }

    pub fn manual_shipping_available(&self) -> bool {
        !self.shipping_simulator
            && self.shipping_manual_enabled
            && self.shipping_contract_read_enabled()
    }

    /// 新合同地址修改提交入口。正式构建须显式打开独立开关及全部既有读取/写入/
    /// 鉴权门禁；`--shipping-simulator` 模式不启用，避免把正式 Modify 语义混进
    /// 模拟器协议。
    pub fn address_modify_available(&self) -> bool {
        !self.shipping_simulator && self.shipping_modify_enabled && self.shipping_write_available()
    }

    pub fn shipping_simulator(&self) -> bool {
        self.shipping_simulator
    }

    /// 打开离线模拟器：仅测试或显式启用 `shipping-simulator` 特性构建的回环联调入口可调用。
    #[cfg(any(test, feature = "shipping-simulator"))]
    pub(crate) fn enable_shipping_simulator(&mut self) {
        self.shipping_simulator = true;
        self.shipping_addresses_enabled = true;
    }

    /// 合同明细写入账号；未配置时为 None（写入路由返回配置错误）。
    pub fn save_credentials(&self) -> Option<(&str, &str)> {
        match (&self.save_user, &self.save_password) {
            (Some(user), Some(password)) => Some((user.as_str(), password.as_str())),
            _ => None,
        }
    }

    /// 测试用配置：不读环境变量，默认不带 OpenAPI 账号。
    #[cfg(test)]
    pub(crate) fn for_test(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            bind: "127.0.0.1:0".into(),
            web_user: "test-web".into(),
            web_password: "test-password".into(),
            api_user: None,
            api_password: None,
            save_user: None,
            save_password: None,
            http_timeout: Duration::from_secs(5),
            state_dir: std::env::temp_dir()
                .join(format!("zb-test-{:032x}", rand::random::<u128>())),
            scheme_sync_interval: Duration::from_secs(1800),
            scheme_scan_max_id: 50,
            scheme_ids: None,
            forward_cache_ttl: Duration::from_secs(0),
            field_options_ttl: Duration::from_secs(300),
            logistics_ttl: Duration::from_secs(300),
            shipping_addresses_enabled: false,
            shipping_manual_enabled: false,
            shipping_modify_enabled: false,
            shipping_contract_enabled: false,
            shipping_observation_enabled: false,
            detail_submissions_enabled: false,
            shipping_write_enabled: false,
            shipping_simulator: false,
            forward_cache_paths: vec!["/webapi/v3/".into()],
            access_token: None,
            shipping_list_token: None,
            api_token_ttl: Duration::from_secs(1800),
            log_json: false,
        }
    }
}

/// 网关缺少 OpenAPI 转发账号：属于部署配置问题，不是上游故障。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingApiCredentials {
    /// 缺失的环境变量名，例如 ["ZB_API_USER", "ZB_API_PASSWORD"]。
    pub missing: Vec<&'static str>,
}

impl std::fmt::Display for MissingApiCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "网关未配置智邦 OpenAPI 账号：缺少 {}",
            self.missing.join("、")
        )
    }
}

impl std::error::Error for MissingApiCredentials {}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(user: Option<&str>, password: Option<&str>) -> Config {
        Config {
            api_user: user.map(str::to_string),
            api_password: password.map(str::to_string),
            ..Config::for_test("http://example.test")
        }
    }

    #[test]
    fn api_credentials_ok_when_both_set() {
        let cfg = config_with(Some("api-user"), Some("api-password"));
        assert_eq!(cfg.api_credentials().unwrap(), ("api-user", "api-password"));
        assert!(cfg.has_api_credentials());
    }

    #[test]
    fn api_credentials_missing_both() {
        let cfg = config_with(None, None);
        let err = cfg.api_credentials().unwrap_err();
        assert_eq!(err.missing, ["ZB_API_USER", "ZB_API_PASSWORD"]);
        let text = err.to_string();
        assert!(text.contains("ZB_API_USER"), "缺少变量名：{text}");
        assert!(text.contains("ZB_API_PASSWORD"), "缺少变量名：{text}");
        assert!(!cfg.has_api_credentials());
    }

    #[test]
    fn api_credentials_missing_one() {
        let cfg = config_with(Some("api-user"), None);
        assert_eq!(
            cfg.api_credentials().unwrap_err().missing,
            ["ZB_API_PASSWORD"]
        );
        let cfg = config_with(None, Some("api-password"));
        assert_eq!(cfg.api_credentials().unwrap_err().missing, ["ZB_API_USER"]);
    }

    #[test]
    fn blank_api_user_counts_as_missing() {
        let cfg = config_with(Some("  "), Some("api-password"));
        assert_eq!(cfg.api_credentials().unwrap_err().missing, ["ZB_API_USER"]);
    }

    fn unique_env_name(prefix: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("{prefix}_{}_{nanos}", std::process::id())
    }

    #[test]
    fn restricted_shipping_token_file() {
        let path = std::env::temp_dir().join(unique_env_name("zb-list"));
        assert!(list_token_file(&path).is_err());
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path).unwrap();
        for bad in ["", " \n", "one\ntwo", "one,two", " abc", "abc\n\n"] {
            std::fs::write(&path, bad).unwrap();
            assert!(list_token_file(&path).is_err());
        }
        std::fs::write(&path, "fixture\r\n").unwrap();
        assert_eq!(list_token_file(&path).unwrap(), "fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(list_token_file(&path).is_err());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn secret_optional_reads_file_variant() {
        let name = unique_env_name("ZB_TEST_API_USER");
        let path = std::env::temp_dir().join(format!("{name}.txt"));
        std::fs::write(&path, "  file-user\n").unwrap();
        std::env::set_var(format!("{name}_FILE"), &path);
        let value = secret_optional(&name).unwrap();
        std::env::remove_var(format!("{name}_FILE"));
        std::fs::remove_file(&path).ok();
        assert_eq!(value.as_deref(), Some("file-user"));
    }

    #[test]
    fn secret_optional_blank_file_means_unset() {
        let name = unique_env_name("ZB_TEST_API_PASSWORD");
        let path = std::env::temp_dir().join(format!("{name}.txt"));
        std::fs::write(&path, "   \n").unwrap();
        std::env::set_var(format!("{name}_FILE"), &path);
        let value = secret_optional(&name).unwrap();
        std::env::remove_var(format!("{name}_FILE"));
        std::fs::remove_file(&path).ok();
        assert_eq!(value, None);
    }

    #[test]
    fn shipping_contract_requires_global_token_and_save_identity() {
        let mut cfg = Config::for_test("http://example.test");
        assert!(!cfg.shipping_simulator());
        cfg.shipping_addresses_enabled = true;
        cfg.shipping_write_enabled = true;
        // Formal mode requires a global caller token for the customer list.
        assert!(!cfg.shipping_customer_list_read_enabled());
        assert!(!cfg.shipping_write_available());
        cfg.access_token = Some("test-token".into());
        assert!(cfg.shipping_customer_list_read_enabled());
        // The contract read gate also requires its dedicated switch and save identity.
        assert!(!cfg.shipping_contract_read_enabled());
        assert!(!cfg.shipping_write_available());

        cfg.shipping_contract_enabled = true;
        assert!(!cfg.shipping_contract_read_enabled());
        assert!(!cfg.shipping_write_available());
        cfg.save_user = Some("test".into());
        cfg.save_password = Some("test".into());
        assert!(cfg.shipping_contract_read_enabled());
        assert!(cfg.shipping_write_available());
        cfg.shipping_modify_enabled = true;
        assert!(cfg.address_modify_available());

        // Simulator mode takes its dedicated isolated branch, while formal mode
        // remains disabled unless all of the above production gates are present.
        cfg.enable_shipping_simulator();
        assert!(cfg.shipping_simulator());
        assert!(cfg.shipping_customer_list_read_enabled());
        assert!(cfg.shipping_contract_read_enabled());
        assert!(cfg.shipping_write_available());
        assert!(!cfg.address_modify_available());
        assert!(!cfg.manual_shipping_available());
    }

    #[test]
    fn secret_optional_uses_env_and_ignores_blank() {
        let name = unique_env_name("ZB_TEST_API_USER_ENV");
        std::env::set_var(&name, "   ");
        assert_eq!(secret_optional(&name).unwrap(), None);
        std::env::set_var(&name, "env-user");
        assert_eq!(secret_optional(&name).unwrap().as_deref(), Some("env-user"));
        std::env::remove_var(&name);
    }
}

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
    /// OpenAPI 账号（用于转发 /webapi/v3/*）
    pub api_user: String,
    pub api_password: String,
    pub http_timeout: Duration,
    /// 镜像与状态文件目录
    pub state_dir: PathBuf,
    /// 价格方案镜像刷新间隔，0 表示只在启动时和手动触发时刷新
    pub scheme_sync_interval: Duration,
    /// 枚举方案 Id 的上限（方案详情接口只能按 Id 取）
    pub scheme_scan_max_id: u32,
    /// 显式指定方案 Id，配置后不再枚举
    pub scheme_ids: Option<Vec<u32>>,
    /// 转发缓存 TTL，0 表示不缓存
    pub forward_cache_ttl: Duration,
    /// 参与缓存的路径前缀（逗号分隔）
    pub forward_cache_paths: Vec<String>,
    /// 调用方鉴权令牌；为空表示不校验（仅建议在回环监听时使用）
    pub access_token: Option<String>,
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

fn secret_optional(name: &str, default: &str) -> Result<String> {
    if let Some(path) = var(&format!("{name}_FILE")) {
        return std::fs::read_to_string(&path)
            .with_context(|| format!("读取 {path} 失败"))
            .map(|s| s.trim().to_string());
    }
    Ok(var(name).unwrap_or_else(|| default.to_string()))
}

fn seconds(name: &str, default: u64) -> Duration {
    Duration::from_secs(var(name).and_then(|v| v.parse().ok()).unwrap_or(default))
}

impl Config {
    pub fn from_env() -> Result<Self> {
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

        Ok(Self {
            base_url,
            bind: var("ZB_BIND").unwrap_or_else(|| "127.0.0.1:8099".into()),
            web_user: required("ZB_WEB_USER")?,
            web_password: secret("ZB_WEB_PASSWORD")?,
            api_user: var("ZB_API_USER").unwrap_or_else(|| "unset".into()),
            api_password: secret_optional("ZB_API_PASSWORD", "unset")?,
            http_timeout: seconds("ZB_HTTP_TIMEOUT_SECONDS", 30),
            state_dir: PathBuf::from(var("ZB_STATE_DIR").unwrap_or_else(|| "./var".into())),
            scheme_sync_interval: seconds("ZB_SCHEME_SYNC_SECONDS", 1800),
            scheme_scan_max_id: var("ZB_SCHEME_SCAN_MAX_ID")
                .and_then(|v| v.parse().ok())
                .unwrap_or(50),
            scheme_ids,
            forward_cache_ttl: seconds("ZB_FORWARD_CACHE_SECONDS", 0),
            forward_cache_paths: var("ZB_FORWARD_CACHE_PATHS")
                .unwrap_or_else(|| "/webapi/v3/".into())
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            access_token: var("ZB_ACCESS_TOKEN"),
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
}

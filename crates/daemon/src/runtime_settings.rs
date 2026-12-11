use crate::CompanionDaemon;
use codex_companion_core::{
    runtime_preferences::{self, RuntimePreferences},
    CompanionError, Result,
};
use serde::Serialize;
use std::time::{Duration, Instant};
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyExitProbe {
    pub ip: String,
    pub country: String,
    pub elapsed_ms: u64,
}
impl CompanionDaemon {
    pub fn runtime_preferences(&self) -> Result<RuntimePreferences> {
        let mut preferences = runtime_preferences::read(&self.store)?;
        let config = self.store.load()?;
        preferences
            .account_proxies
            .retain(|id, _| config.providers.contains_key(id));
        Ok(preferences)
    }
    pub fn save_runtime_preferences(
        &self,
        preferences: RuntimePreferences,
    ) -> Result<RuntimePreferences> {
        let config = self.store.load()?;
        if preferences
            .account_proxies
            .keys()
            .any(|id| !config.providers.contains_key(id))
        {
            return Err(CompanionError::InvalidConfig(
                "账号已删除，请重新加载".into(),
            ));
        }
        runtime_preferences::save(&self.store, &preferences)?;
        runtime_preferences::read(&self.store)
    }
    pub async fn probe_account_proxy(&self, provider_id: &str) -> Result<ProxyExitProbe> {
        if !self.store.load()?.providers.contains_key(provider_id) {
            return Err(CompanionError::InvalidConfig("账号不存在".into()));
        }
        let started = Instant::now();
        let client = runtime_preferences::provider_http_client_builder(&self.store, provider_id)?
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| CompanionError::InvalidConfig("无法创建出口检测客户端".into()))?;
        let mut response =
            client.get("https://ipwho.is/").send().await.map_err(|_| {
                CompanionError::InvalidConfig("出口检测失败，请检查代理连接".into())
            })?;
        if !response.status().is_success() {
            return Err(CompanionError::InvalidConfig(
                "出口检测服务暂时不可用".into(),
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| CompanionError::InvalidConfig("出口检测响应中断".into()))?
        {
            if bytes.len() + chunk.len() > 65536 {
                return Err(CompanionError::InvalidConfig("出口检测响应过大".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| CompanionError::InvalidConfig("出口检测响应无效".into()))?;
        let ip = value["ip"]
            .as_str()
            .filter(|v| v.parse::<std::net::IpAddr>().is_ok())
            .ok_or_else(|| CompanionError::InvalidConfig("出口检测未返回 IP".into()))?;
        Ok(ProxyExitProbe {
            ip: ip.into(),
            country: value["country"].as_str().unwrap_or("未知").into(),
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }
}

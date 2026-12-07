use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use tracing::error;

#[derive(Debug, Deserialize)]
pub struct UserInfo {
    pub username: String,
    pub displayName: String,
    pub password: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct MqttServerInfo {
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub rebootDeviceOnConnect: bool,
}

// Optional section "ngrok". Missing section or missing/false "enabled" means: no ngrok updater.
// The other fields are only checked when ngrok is enabled.
#[derive(Debug, Deserialize, Clone, Default)]
#[serde(default)]
pub struct NgrokConfig {
    pub enabled: bool,
    // Corresponds to the API key in http-redirect/secrets.inc.php
    pub apiKey: String,
    // Address of the doorgateway, which redirects to the current ngrok tunnel
    pub doorgateWayAddress: String,
    // URL that uploads the tunnel address, with the placeholders
    // {DOORGATEWAY_ADDR}, {API_KEY} and {NGROK_ADDRESS}
    pub doorgateWayUploadSchema: String,
}

impl NgrokConfig {
    pub fn generateUploadURL(&self, ngrokAddress: &str) -> String {
        self.doorgateWayUploadSchema
            .replace("{DOORGATEWAY_ADDR}", &self.doorgateWayAddress)
            .replace("{API_KEY}", &self.apiKey)
            .replace("{NGROK_ADDRESS}", ngrokAddress)
    }

    pub fn getFetchURL(&self) -> String {
        self.doorgateWayAddress.clone()
    }
}

fn defaultLogRetentionDays() -> u32 {
    180
}

#[derive(Debug, Deserialize)]
pub struct ConfigFileFormat {
    pub users: Vec<UserInfo>,
    pub httpPort: u16,
    pub mqttServers: Vec<MqttServerInfo>,
    pub mqttClientId: String,
    #[serde(default = "defaultLogRetentionDays")]
    pub logRetentionDays: u32,
    // Tokens accepted by the rule API, see http/httpApi.rs. Without a token there is no API at all.
    #[serde(default)]
    pub apiTokens: Vec<String>,
    #[serde(default)]
    pub ngrok: Option<NgrokConfig>,
}

pub struct ConfigStore {
    pub users: HashMap<String, UserInfo>,
    pub httpPort: u16,
    pub mqttServers: Vec<MqttServerInfo>,
    pub mqttClientId: String,
    pub logRetentionDays: u32,
    pub apiTokens: Vec<String>,
    // Only set if the ngrok section exists and is enabled
    pub ngrok: Option<NgrokConfig>,
}

impl ConfigStore {
    pub fn new(configFile: String) -> Self {
        // Read and parse config file
        let file_content = match fs::read_to_string(configFile) {
            Ok(content) => content,
            Err(e) => ConfigStore::handleError("Failed to read config file", e),
        };
        let config: ConfigFileFormat = match serde_json::from_str(&file_content) {
            Ok(cfg) => cfg,
            Err(e) => ConfigStore::handleError("Failed to parse config file", e),
        };

        // Ngrok is used only if explicitly enabled. Then all its fields are required.
        let ngrok = config.ngrok.filter(|n| n.enabled);
        if let Some(n) = &ngrok {
            if n.apiKey.is_empty() || n.doorgateWayAddress.is_empty() || n.doorgateWayUploadSchema.is_empty() {
                ConfigStore::handleError(
                    "Invalid config file",
                    "ngrok is enabled, but apiKey, doorgateWayAddress or doorgateWayUploadSchema is missing",
                );
            }
        }

        // Put users into a hashmap
        let users = config.users.into_iter().map(|u| (u.username.clone(), u)).collect();

        ConfigStore {
            users: users,
            httpPort: config.httpPort,
            mqttServers: config.mqttServers,
            mqttClientId: config.mqttClientId,
            logRetentionDays: config.logRetentionDays,
            apiTokens: config.apiTokens,
            ngrok,
        }
    }

    // ---------------------------- Helpers ----------------------------

    pub fn handleError<T>(msg: &str, err: T) -> !
    where
        T: std::fmt::Display,
    {
        error!("{}: {}", msg, err);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploadUrlReplacesAllPlaceholders() {
        let ngrok = NgrokConfig {
            enabled: true,
            apiKey: "KEY".to_string(),
            doorgateWayAddress: "https://example.org/gw".to_string(),
            doorgateWayUploadSchema: "{DOORGATEWAY_ADDR}/setServerAddress.php?API_KEY={API_KEY}&ADDRESS={NGROK_ADDRESS}".to_string(),
        };
        assert_eq!(
            ngrok.generateUploadURL("https://abc.ngrok.app"),
            "https://example.org/gw/setServerAddress.php?API_KEY=KEY&ADDRESS=https://abc.ngrok.app"
        );
        assert_eq!(ngrok.getFetchURL(), "https://example.org/gw");
    }

    #[test]
    fn ngrokSectionIsOptionalAndDisabledByDefault() {
        let base = r#""users": [], "httpPort": 1, "mqttServers": [], "mqttClientId": "x""#;
        let noSection: ConfigFileFormat = serde_json::from_str(&format!("{{{}}}", base)).unwrap();
        assert!(noSection.ngrok.is_none());
        let noEnabled: ConfigFileFormat = serde_json::from_str(&format!(r#"{{{}, "ngrok": {{"apiKey": "k"}}}}"#, base)).unwrap();
        assert!(!noEnabled.ngrok.unwrap().enabled);
    }
}

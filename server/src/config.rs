use serde::{Deserialize, Serialize};

#[derive(Deserialize, Clone)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}
impl LogLevel {
    pub fn as_level(&self) -> tracing::Level {
        match self {
            LogLevel::Info => tracing::Level::INFO,
            LogLevel::Warn => tracing::Level::WARN,
            LogLevel::Error => tracing::Level::ERROR,
        }
    }
}
#[derive(Deserialize, Clone)]
pub struct LoggerConfig {
    pub level: LogLevel,
}
/// OTLP export of traces, metrics and logs. Disabled unless configured.
#[derive(Deserialize, Clone)]
#[serde(default)]
pub struct TelemetryConfig {
    pub enabled: bool,
    /// OTLP/HTTP base URL; `/v1/traces`, `/v1/metrics` and `/v1/logs` are appended.
    pub endpoint: String,
    /// Value for the `Authorization` header, e.g. `Basic <base64>`.
    pub authorization: Option<String>,
    pub service_name: String,
    /// Fraction of traces to keep (0.0 - 1.0). Metrics are never sampled.
    pub trace_sample_ratio: f64,
    pub metrics_interval_secs: u64,
    /// Minimum level of this server's own logs to export (stderr uses `[logger]`).
    pub log_level: LogLevel,
    /// OpenObserve stream for logs (sent as the `stream-name` header; empty
    /// sends none).
    pub logs_stream: String,
}
impl Default for TelemetryConfig {
    fn default() -> Self {
        TelemetryConfig {
            enabled: false,
            endpoint: "http://127.0.0.1:5080/api/default".to_string(),
            authorization: None,
            service_name: "group-ironmen-server".to_string(),
            trace_sample_ratio: 0.01,
            metrics_interval_secs: 30,
            log_level: LogLevel::Info,
            logs_stream: "groupironmen".to_string(),
        }
    }
}
#[derive(Serialize, Deserialize, Clone)]
pub struct CaptchaConfig {
    pub enabled: bool,
    pub sitekey: String,
    #[serde(skip_serializing)]
    pub secret: String,
}
#[derive(Deserialize, Clone)]
pub struct Config {
    pub pg: deadpool_postgres::Config,
    #[serde(default = "default_logger_config")]
    pub logger: LoggerConfig,
    #[serde(default = "default_captcha_config")]
    pub hcaptcha: CaptchaConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
}
fn default_logger_config() -> LoggerConfig {
    LoggerConfig {
        level: LogLevel::Info,
    }
}
fn default_captcha_config() -> CaptchaConfig {
    CaptchaConfig {
        enabled: false,
        sitekey: "".to_string(),
        secret: "".to_string(),
    }
}
impl Config {
    pub fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        let config_str = std::fs::read_to_string("config.toml")?;
        Ok(basic_toml::from_str(&config_str)?)
    }
}

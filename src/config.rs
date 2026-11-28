//! App configuration and target list. On first run it seeds generic defaults
//! (auto-detected gateway + a couple of internet hosts) and persists everything
//! — ping interval, display window, bandwidth presentation, and targets — to
//! `settings.json`.
//! Defaults query the first active IPv4 gateway through the native adapter API
//! on each load, before saved targets are applied, falling back to 192.168.1.1.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// A ping target. `ip` self-heals from the ARP table when `mac` is set. Named
/// `host` in the config file since it may be a hostname rather than an IP.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    #[serde(rename = "host")]
    pub ip: String,
    #[serde(default)]
    pub mac: Option<String>,
}

impl Target {
    pub fn new(name: &str, ip: &str, mac: Option<&str>) -> Self {
        Self {
            name: name.into(),
            ip: ip.into(),
            mac: mac.map(Into::into),
        }
    }
}

/// The set of display-window options (in minutes) the UI offers.
pub const WINDOW_MINS: [i64; 7] = [1, 5, 10, 30, 60, 180, 360];

pub struct Config {
    /// When set, the monitor picks the interval itself: slow while everything
    /// is healthy, fast right after a drop. `interval_ms` is then only the
    /// manual value to fall back to if auto is turned off again.
    pub auto_interval: bool,
    pub interval_ms: u32,
    pub window_mins: i64,
    pub stacked_bandwidth: bool,
    pub packet_loss_alert_threshold: u32,
    pub timeout_ms: u32,
    pub history_max_age_ms: i64,
    pub history_max_samples: usize,
    pub mac_resolve_ms: u64,
    pub targets: Vec<Target>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auto_interval: true,
            interval_ms: 1000,
            window_mins: 10,
            stacked_bandwidth: true,
            packet_loss_alert_threshold: 15,
            timeout_ms: 1500,
            history_max_age_ms: 6 * 60 * 60 * 1000,
            history_max_samples: 60_000,
            mac_resolve_ms: 30_000,
            targets: default_targets(),
        }
    }
}

/// Generic starter targets for a fresh install: the machine's own gateway plus
/// two well-known internet endpoints. No hardcoded MAC.
fn default_targets() -> Vec<Target> {
    targets_from_gateway(crate::network_info::query_gateway())
}

fn targets_from_gateway(result: Result<Option<Ipv4Addr>, String>) -> Vec<Target> {
    let gateway = match result {
        Ok(Some(gateway)) => gateway,
        Ok(None) => Ipv4Addr::new(192, 168, 1, 1),
        Err(error) => {
            eprintln!("failed to detect default gateway: {error}");
            Ipv4Addr::new(192, 168, 1, 1)
        }
    };
    vec![
        Target::new("Gateway", &gateway.to_string(), None),
        Target::new("Internet (8.8.8.8)", "8.8.8.8", None),
        Target::new("MSFT NCSI", "www.msftconnecttest.com", None),
    ]
}

/// On-disk settings schema (v5). Fields default individually so older files
/// (`{"intervalMs":N}`) still parses and migrates cleanly. `autoInterval`
/// defaults to `false` so upgrading users keep the fixed interval they chose;
/// only fresh installs get auto (via `Config::default`).
#[derive(Serialize, Deserialize)]
struct Settings {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(rename = "autoInterval", default)]
    auto_interval: bool,
    #[serde(rename = "intervalMs", default = "default_interval")]
    interval_ms: u32,
    #[serde(rename = "windowMins", default = "default_window")]
    window_mins: i64,
    #[serde(rename = "stackedBandwidth", default = "default_stacked_bandwidth")]
    stacked_bandwidth: bool,
    #[serde(
        rename = "packetLossAlertThreshold",
        default = "default_packet_loss_alert_threshold"
    )]
    packet_loss_alert_threshold: u32,
    #[serde(default)]
    targets: Vec<Target>,
}

fn default_version() -> u32 {
    5
}
fn default_interval() -> u32 {
    1000
}
fn default_window() -> i64 {
    10
}
fn default_stacked_bandwidth() -> bool {
    true
}
fn default_packet_loss_alert_threshold() -> u32 {
    15
}

impl Config {
    /// Load defaults, then apply persisted settings. Migrates old files and, on
    /// first run, writes out the seeded defaults so they're stable thereafter.
    pub fn load() -> Self {
        let mut cfg = Config::default();
        match std::fs::read_to_string(settings_path())
            .ok()
            .and_then(|t| serde_json::from_str::<Settings>(&t).ok())
        {
            Some(s) => {
                cfg.auto_interval = s.auto_interval;
                cfg.interval_ms = clamp_interval(s.interval_ms);
                cfg.window_mins = clamp_window(s.window_mins);
                cfg.stacked_bandwidth = s.stacked_bandwidth;
                cfg.packet_loss_alert_threshold =
                    clamp_packet_loss_alert_threshold(s.packet_loss_alert_threshold);
                if !s.targets.is_empty() {
                    cfg.targets = s.targets;
                }
            }
            None => {
                // First run (or an unreadable file): persist the seeded defaults.
                save_settings(
                    cfg.auto_interval,
                    cfg.interval_ms,
                    cfg.window_mins,
                    cfg.stacked_bandwidth,
                    cfg.packet_loss_alert_threshold,
                    &cfg.targets,
                );
            }
        }
        cfg
    }
}

/// Clamp the ping interval to the same 1s..60s range as the Node app.
pub fn clamp_interval(ms: u32) -> u32 {
    ms.clamp(1000, 60_000)
}

/// Snap a window value to one of the offered options, defaulting to 10 min.
pub fn clamp_window(mins: i64) -> i64 {
    if WINDOW_MINS.contains(&mins) {
        mins
    } else {
        10
    }
}

pub fn clamp_packet_loss_alert_threshold(percent: u32) -> u32 {
    percent.min(100)
}

/// Persist all settings to `settings.json`.
pub fn save_settings(
    auto_interval: bool,
    interval_ms: u32,
    window_mins: i64,
    stacked_bandwidth: bool,
    packet_loss_alert_threshold: u32,
    targets: &[Target],
) {
    let settings = Settings {
        version: 5,
        auto_interval,
        interval_ms,
        window_mins,
        stacked_bandwidth,
        packet_loss_alert_threshold,
        targets: targets.to_vec(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&settings) {
        let _ = std::fs::write(settings_path(), json);
    }
}

/// Directory next to the executable, so data files sit beside the app.
fn data_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn history_path() -> PathBuf {
    data_dir().join("history.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_targets_preserve_gateway_fallback_and_internet_hosts() {
        for (result, expected) in [
            (Ok(Some(Ipv4Addr::new(192, 0, 2, 1))), "192.0.2.1"),
            (Ok(None), "192.168.1.1"),
            (
                Err("GetAdaptersAddresses failed with error 5".into()),
                "192.168.1.1",
            ),
        ] {
            let targets = targets_from_gateway(result);
            let actual: Vec<_> = targets
                .iter()
                .map(|target| {
                    (
                        target.name.as_str(),
                        target.ip.as_str(),
                        target.mac.as_deref(),
                    )
                })
                .collect();
            assert_eq!(
                actual,
                [
                    ("Gateway", expected, None),
                    ("Internet (8.8.8.8)", "8.8.8.8", None),
                    ("MSFT NCSI", "www.msftconnecttest.com", None),
                ]
            );
        }
    }

    #[test]
    #[ignore = "reads local adapter configuration; does not start network monitoring"]
    fn native_gateway_defaults() {
        crate::network_info::query_gateway().expect("native gateway enumeration failed");
        let cfg = Config::default();
        assert_eq!(cfg.targets.len(), 3);
        assert!(cfg.targets[0].ip.parse::<Ipv4Addr>().is_ok());
    }

    #[test]
    fn older_settings_default_the_alert_threshold() {
        let settings: Settings =
            serde_json::from_str(r#"{"version":2,"intervalMs":1000,"windowMins":10}"#).unwrap();
        assert_eq!(
            settings.packet_loss_alert_threshold,
            default_packet_loss_alert_threshold()
        );
        assert!(settings.stacked_bandwidth);
    }

    #[test]
    fn overlaid_bandwidth_setting_is_preserved() {
        let settings: Settings = serde_json::from_str(
            r#"{"version":5,"intervalMs":1000,"windowMins":10,"stackedBandwidth":false}"#,
        )
        .unwrap();
        assert!(!settings.stacked_bandwidth);
    }

    #[test]
    fn clamps_alert_threshold_to_a_percentage() {
        assert_eq!(clamp_packet_loss_alert_threshold(15), 15);
        assert_eq!(clamp_packet_loss_alert_threshold(101), 100);
    }
}

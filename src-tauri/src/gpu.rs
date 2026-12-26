use crate::{
    error::error,
    execution::{capture_command, remote_command},
    model::{RuntimeSettings, Server},
    operation::Cancel,
    ssh::ConnectionRoute,
    state::AppState,
};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const NVIDIA_QUERY_COMMAND: &str = "nvidia-smi --query-gpu=index,uuid,name,memory.total,memory.used,utilization.gpu,temperature.gpu --format=csv,noheader,nounits";
const MAX_ERROR_CHARS: usize = 400;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuDevice {
    pub index: u32,
    pub uuid: Option<String>,
    pub name: Option<String>,
    pub memory_total_mib: Option<u64>,
    pub memory_used_mib: Option<u64>,
    pub utilization_percent: Option<u32>,
    pub temperature_c: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuStatus {
    pub server_id: String,
    pub status: String,
    pub gpus: Vec<GpuDevice>,
    pub updated_at: String,
    pub error: Option<String>,
}

fn optional_field(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value = trimmed
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(trimmed)
        .trim();
    if value.is_empty() {
        return None;
    }
    let lowered = value.to_ascii_lowercase();
    if matches!(
        lowered.as_str(),
        "n/a" | "na" | "not supported" | "not available" | "unknown" | "none"
    ) {
        return None;
    }
    Some(value.to_owned())
}

fn parse_number(raw: &str) -> Option<f64> {
    optional_field(raw)?
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn parse_mib(raw: &str) -> Option<u64> {
    parse_number(raw).map(|value| value.round() as u64)
}

fn parse_u32(raw: &str) -> Option<u32> {
    parse_number(raw).map(|value| value.round().min(u32::MAX as f64) as u32)
}

pub fn parse_gpu_devices(output: &str) -> Vec<GpuDevice> {
    let mut devices: Vec<GpuDevice> = output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let fields: Vec<&str> = line.split(',').map(str::trim).collect();
            if fields.len() != 7 {
                return None;
            }
            let index = fields[0].parse::<u32>().ok()?;
            Some(GpuDevice {
                index,
                uuid: optional_field(fields[1]),
                name: optional_field(fields[2]),
                memory_total_mib: parse_mib(fields[3]),
                memory_used_mib: parse_mib(fields[4]),
                utilization_percent: parse_u32(fields[5]),
                temperature_c: parse_u32(fields[6]),
            })
        })
        .collect();
    devices.sort_by_key(|device| device.index);
    devices
}

fn unsupported_output(output: &str) -> bool {
    let lowered = output.to_ascii_lowercase();
    lowered.contains("command not found")
        || lowered.contains("nvidia-smi: not found")
        || lowered.contains("nvidia-smi: no such file or directory")
        || lowered.contains("nvidia-smi not found")
        || lowered.contains("no devices were found")
        || lowered.contains("no nvidia gpus")
}

fn error_snippet(output: &str, exit_code: i32) -> String {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return format!("nvidia-smi exited with code {exit_code}");
    }
    let compact = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    let snippet: String = compact.chars().take(MAX_ERROR_CHARS).collect();
    format!("nvidia-smi exited with code {exit_code}: {snippet}")
}

fn status_from_capture(server_id: &str, exit_code: i32, output: &str) -> GpuStatus {
    let updated_at = chrono::Utc::now().to_rfc3339();
    if exit_code == 127 || (exit_code != 0 && unsupported_output(output)) {
        return GpuStatus {
            server_id: server_id.to_owned(),
            status: "unsupported".into(),
            gpus: Vec::new(),
            updated_at,
            error: None,
        };
    }
    if exit_code != 0 {
        return GpuStatus {
            server_id: server_id.to_owned(),
            status: "failed".into(),
            gpus: Vec::new(),
            updated_at,
            error: Some(error_snippet(output, exit_code)),
        };
    }
    let gpus = parse_gpu_devices(output);
    if gpus.is_empty() {
        return GpuStatus {
            server_id: server_id.to_owned(),
            status: "unsupported".into(),
            gpus,
            updated_at,
            error: if output.trim().is_empty() {
                None
            } else {
                optional_field(output.lines().next().unwrap_or(""))
            },
        };
    }
    GpuStatus {
        server_id: server_id.to_owned(),
        status: "ok".into(),
        gpus,
        updated_at,
        error: None,
    }
}

fn query_remote(
    state: &Arc<AppState>,
    server: &Server,
    route: &ConnectionRoute,
    settings: &RuntimeSettings,
) -> Result<(i32, String)> {
    let command = remote_command(server, NVIDIA_QUERY_COMMAND, "");
    let cancel = Cancel::observe(state, "desktop");
    let captured = capture_command(state, settings, route, &command, &cancel)?;
    Ok((
        captured.exit_code,
        String::from_utf8_lossy(&captured.output).into_owned(),
    ))
}

pub fn query(state: &Arc<AppState>, server_id: &str) -> Result<GpuStatus> {
    let server = state.server(server_id)?;
    ensure!(
        server.enabled,
        error("SERVER_DISABLED", "Server is disabled")
    );
    let route = state.route(server_id)?;
    let settings = state.settings.lock().unwrap().clone();
    match query_remote(state, &server, &route, &settings) {
        Ok((exit_code, output)) => Ok(status_from_capture(&server.id, exit_code, &output)),
        Err(error) => Ok(GpuStatus {
            server_id: server.id,
            status: "failed".into(),
            gpus: Vec::new(),
            updated_at: chrono::Utc::now().to_rfc3339(),
            error: Some(crate::error::error_message(&error)),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_csv_and_keeps_missing_fields() {
        let output = "1, GPU-b, NVIDIA RTX A6000, 49140, [N/A], [Not Supported], [N/A]\n0, GPU-a, NVIDIA RTX A6000, 49140, 36500, 82, 64\nexec failed, extra\n";
        let devices = parse_gpu_devices(output);
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].index, 0);
        assert_eq!(devices[0].uuid.as_deref(), Some("GPU-a"));
        assert_eq!(devices[0].name.as_deref(), Some("NVIDIA RTX A6000"));
        assert_eq!(devices[0].memory_total_mib, Some(49140));
        assert_eq!(devices[0].memory_used_mib, Some(36500));
        assert_eq!(devices[0].utilization_percent, Some(82));
        assert_eq!(devices[0].temperature_c, Some(64));
        assert_eq!(devices[1].index, 1);
        assert_eq!(devices[1].memory_used_mib, None);
        assert_eq!(devices[1].utilization_percent, None);
        assert_eq!(devices[1].temperature_c, None);
    }

    #[test]
    fn classifies_unsupported_and_failed_queries() {
        let unsupported = status_from_capture("s1", 127, "sh: 1: nvidia-smi: command not found\n");
        assert_eq!(unsupported.status, "unsupported");
        assert!(unsupported.gpus.is_empty());
        assert!(unsupported.error.is_none());

        let missing = status_from_capture("s1", 0, "No devices were found\n");
        assert_eq!(missing.status, "unsupported");

        let failed = status_from_capture(
            "s1",
            9,
            "NVIDIA-SMI has failed because it couldn't communicate with the NVIDIA driver\n",
        );
        assert_eq!(failed.status, "failed");
        assert!(failed
            .error
            .as_deref()
            .is_some_and(|message| message.contains("exited with code 9")));

        let ok = status_from_capture("s1", 0, "0, GPU-a, NVIDIA L20, 46068, 1024, 5, 41\n");
        assert_eq!(ok.status, "ok");
        assert_eq!(ok.gpus.len(), 1);
        assert_eq!(ok.gpus[0].name.as_deref(), Some("NVIDIA L20"));
    }
}

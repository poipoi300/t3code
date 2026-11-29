use serde_json::{Value, json};
use t3_contracts::{
    resource_telemetry::{ResourceTelemetryHistory, ResourceTelemetrySnapshot},
    server::{ServerProcessDiagnosticsResult, ServerTraceDiagnosticsResult},
};

use super::Read;

// Project measurements explicitly: even an unlabelled argument, span name or error can contain a secret.
pub(super) fn render(
    snapshot: &Read<ResourceTelemetrySnapshot>,
    processes: &Read<ServerProcessDiagnosticsResult>,
    history: &Read<ResourceTelemetryHistory>,
    traces: &Read<ServerTraceDiagnosticsResult>,
) -> String {
    let snapshot = snapshot.value().map(|value| {
        json!({
            "sampleIntervalMs": value.sample_interval_ms,
            "groups": value.groups,
            "nativeStatus": value.health.native.status,
            "desktopStatus": value.health.desktop.status,
            "processes": value.processes.iter().map(|p| json!({
                "identity": p.identity, "ppid": p.ppid, "category": p.category,
                "cpuPercent": p.cpu_percent, "residentBytes": p.resident_bytes,
                "ioReadBytes": p.io_read_bytes, "ioWriteBytes": p.io_write_bytes,
            })).collect::<Vec<_>>(),
        })
    });
    let processes = processes.value().map(|value| {
        json!({
            "processCount": value.process_count,
            "totalRssBytes": value.total_rss_bytes,
            "totalCpuPercent": value.total_cpu_percent,
            "processes": value.processes.iter().map(|p| json!({
                "pid": p.pid, "ppid": p.ppid, "startTimeMs": p.start_time_ms,
                "cpuPercent": p.cpu_percent, "rssBytes": p.rss_bytes,
            })).collect::<Vec<_>>(),
        })
    });
    let history = history.value().map(|value| {
        json!({
            "windowMs": value.window_ms,
            "bucketMs": value.bucket_ms,
            "retainedSampleCount": value.retained_sample_count,
            "buckets": value.buckets.iter().map(|b| json!({
                "avgCpuPercent": b.avg_cpu_percent, "maxCpuPercent": b.max_cpu_percent,
                "maxRssBytes": b.max_rss_bytes, "maxProcessCount": b.max_process_count,
                "ioReadBytes": b.io_read_bytes, "ioWriteBytes": b.io_write_bytes,
            })).collect::<Vec<_>>(),
        })
    });
    let traces = traces.value().map(|value| {
        json!({
            "recordCount": value.record_count, "parseErrorCount": value.parse_error_count,
            "failureCount": value.failure_count, "interruptionCount": value.interruption_count,
            "slowSpanCount": value.slow_span_count,
        })
    });
    let sections = [
        ("resources", snapshot),
        ("processes", processes),
        ("history", history),
        ("traces", traces),
    ];
    let report = sections
        .into_iter()
        .filter_map(|(name, value)| Some((name.into(), value?)))
        .collect::<serde_json::Map<_, _>>();
    serde_json::to_string_pretty(&Value::Object(report)).unwrap_or_else(|_| "{}".to_owned())
}
